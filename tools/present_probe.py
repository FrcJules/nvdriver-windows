"""Check D3D11 back buffers, Present results and visible pixels on Windows x64.

Run on the interactive desktop with a bounded external timeout. The default
renderer is software. For a preflighted VFIO test use --driver hardware and
verify the reported adapter. Repeat with --no-readback to check the effect of
the synchronous staging copy. This diagnostic does not measure frame rate.
"""
import argparse
from contextlib import ExitStack
import ctypes as c
from itertools import product
import json
from pathlib import Path
import sys
import uuid


P, U, I, F = c.c_void_p, c.c_uint32, c.c_int32, c.c_float
COLORS = ((255, 128, 0), (0, 192, 255))


class WindowClass(c.Structure):
    _fields_ = [("style", U), ("proc", P), ("extra", I), ("bytes", I),
                ("instance", P), ("icon", P), ("cursor", P), ("brush", P),
                ("menu", P), ("name", c.c_wchar_p)]


class Chain(c.Structure):
    _fields_ = [("mode", U * 7), ("samples", U * 2), ("usage", U),
                ("count", U), ("window", P), ("windowed", I),
                ("effect", U), ("flags", U)]


class Mapped(c.Structure):
    _fields_ = [("data", P), ("pitch", U), ("depth_pitch", U)]


class Adapter(c.Structure):
    _fields_ = [("name", c.c_wchar * 128), ("vendor", U), ("device", U),
                ("subsystem", U), ("revision", U), ("memory", c.c_size_t * 3),
                ("luid", c.c_uint64)]


def bind(lib, name, result, *types):
    fn = getattr(lib, name)
    fn.argtypes, fn.restype = types, result
    return fn


def method(obj, index, result, *types):
    # COM slots from Windows SDK 10.0.26100.0 d3d11.h and dxgi.h.
    table = c.cast(obj, c.POINTER(c.POINTER(P)))[0]
    return c.WINFUNCTYPE(result, P, *types)(table[index])


def guid(value):
    return (c.c_ubyte * 16).from_buffer_copy(uuid.UUID(value).bytes_le)


def check(op, hr):
    if hr != 0:
        raise RuntimeError(f"{op} returned 0x{hr & 0xffffffff:08x}")


def own(stack, obj):
    if not obj.value:
        raise RuntimeError("null COM object")
    stack.callback(method(obj, 2, U), obj)
    return obj


def create(stack, obj, slot, label, types, *args):
    result = P()
    hr = method(obj, slot, I, *types, P)(obj, *args, c.byref(result))
    check(label, hr)
    return own(stack, result)


def shader(stack, dev, stage, source):
    blob = P()
    hr = compile_shader(source, len(source), None, None, None, b"main", stage,
                        0, 0, c.byref(blob), None)
    check("D3DCompile", hr)
    own(stack, blob)
    data = method(blob, 3, P)(blob)
    size = method(blob, 4, c.c_size_t)(blob)
    return create(stack, dev, 12 if stage == b"vs_5_0" else 15, "CreateShader",
                  (P, c.c_size_t, P), data, size, None)


def read_pixel(ctx, staging, back, fmt, x, y):
    method(ctx, 47, None, P, P)(ctx, staging, back)
    mapped = Mapped()
    check("Map", method(ctx, 14, I, P, U, U, U, P)(
        ctx, staging, 0, 1, 0, c.byref(mapped)))
    try:
        if not mapped.data or mapped.pitch < 4 * (x + 1):
            raise RuntimeError("invalid mapped texture")
        pixel = c.string_at(mapped.data + y * mapped.pitch + x * 4, 3)
        return list(pixel if fmt == 28 else pixel[::-1])
    finally:
        method(ctx, 15, None, P, U)(ctx, staging, 0)


def near(actual, expected):
    return actual is not None and len(actual) == 3 and all(
        abs(a - b) <= 1 for a, b in zip(actual, expected))


def desktop(window, x, y, expected):
    point = (I * 2)(x, y)
    if not to_screen(window, point):
        raise RuntimeError("ClientToScreen failed")
    packed = c.c_int64.from_buffer_copy(point)
    dc = get_dc(None)
    if not dc:
        raise RuntimeError("GetDC failed")
    try:
        for _ in range(8):
            check("DwmFlush", flush())
            if window_at(packed) != window:
                raise RuntimeError("sample point obscured or outside window")
            value = get_pixel(dc, *point)
            if value == 0xffffffff:
                raise RuntimeError("GetPixel failed")
            rgb = list(value.to_bytes(4, "little")[:3])
            if near(rgb, expected):
                break
        return rgb
    finally:
        release_dc(None, dc)


def probe(opts, fmt, effect, draw, report):
    w, h = opts.width, opts.height
    x, y = w // 2, h // 2
    with ExitStack() as stack:
        window = make_window(8, wc.name, "D3D11 Present check", 0x90000000,
                             0, 0, w, h, None, None, wc.instance, None)
        if not window:
            raise RuntimeError("CreateWindowExW failed")
        stack.callback(destroy, window)
        if not show_window(window, P(-1), 0, 0, w, h, 0x40):
            raise RuntimeError("SetWindowPos failed")
        update(window)
        desc = Chain((U * 7)(w, h, 0, 1, fmt, 0, 0), (U * 2)(1, 0), 0x20, 2,
                     window, 1, effect, 0)
        chain, dev, level, ctx = P(), P(), U(), P()
        check("CreateDeviceAndSwapChain", create_device(
            None, 5 if opts.driver == "warp" else 1, None, 0, None, 0, 7,
            c.byref(desc), c.byref(chain), c.byref(dev), c.byref(level), c.byref(ctx)))
        for obj in (dev, chain, ctx):
            own(stack, obj)
        dxgi = create(stack, dev, 0, "QueryInterface", (P,),
                      guid("54ec77fa-1377-44e6-8c32-88fd5f44c84c"))
        adapter = create(stack, dxgi, 7, "GetAdapter", ())
        info = Adapter()
        check("GetDesc", method(adapter, 8, I, P)(adapter, c.byref(info)))
        report.update(adapter=info.name, vendor=hex(info.vendor), device=hex(info.device),
                      luid=hex(info.luid), level=hex(level.value))
        back = create(stack, chain, 9, "GetBuffer", (U, P), 0,
                      guid("6f15aaf2-d208-4e89-9ab4-489535d34f9c"))
        view = create(stack, dev, 9, "CreateRenderTargetView", (P, P), back, None)
        if not opts.no_readback:
            # D3D11_TEXTURE2D_DESC with STAGING and CPU_ACCESS_READ.
            tex = (U * 11)(w, h, 1, 1, fmt, 1, 0, 3, 0, 0x20000, 0)
            staging = create(stack, dev, 5, "CreateTexture2D", (P, P), tex, None)
        if draw:
            vs = shader(stack, dev, b"vs_5_0", b"""
                float4 main(uint i : SV_VertexID) : SV_Position {
                    float2 xy = float2((i << 1) & 2, i & 2);
                    return float4(xy * float2(2,-2) + float2(-1,1), 0, 1);
                }""")
            method(ctx, 11, None, P, P, U)(ctx, vs, None, 0)
            method(ctx, 24, None, U)(ctx, 4)
            method(ctx, 44, None, U, P)(ctx, 1, (F * 6)(0, 0, w, h, 0, 1))
        for rgb in COLORS:
            frame = dict(expected=list(rgb))
            report["frames"].append(frame)
            color = (0, 0, 0) if draw else rgb
            rgba = (F * 4)(*(v / 255 for v in color), 1)
            method(ctx, 50, None, P, P)(ctx, view, rgba)
            if draw:
                ps = shader(stack, dev, b"ps_5_0",
                            b"float4 main():SV_Target{return float4(%d,%d,%d,255)/255.0;}" % rgb)
                method(ctx, 33, None, U, P, P)(ctx, 1, c.byref(view), None)
                method(ctx, 9, None, P, P, U)(ctx, ps, None, 0)
                method(ctx, 13, None, U, U)(ctx, 3, 0)
            if not opts.no_readback:
                frame["back"] = read_pixel(ctx, staging, back, fmt, x, y)
            hr = method(chain, 8, I, U, U)(chain, 1, 0)
            frame["present"] = f"0x{hr & 0xffffffff:08x}"
            if hr:
                reason = method(dev, 39, I)(dev)
                frame["removed"] = f"0x{reason & 0xffffffff:08x}"
                check("Present", hr)
            frame["desktop"] = desktop(window, x, y, rgb)
            frame["ok"] = (opts.no_readback or near(frame["back"], rgb)) and near(frame["desktop"], rgb)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", choices=("warp", "hardware"), default="warp")
    parser.add_argument("--width", type=int, default=400)
    parser.add_argument("--height", type=int, default=400)
    parser.add_argument("--no-readback", action="store_true")
    parser.add_argument("--output", type=Path, required=True)
    opts = parser.parse_args()
    if not (2 <= opts.width <= 8192 and 2 <= opts.height <= 8192):
        parser.error("expected dimensions from 2 through 8192")
    failed = False
    with opts.output.open("x", encoding="utf-8") as stream:
        for fmt, effect, draw in product((28, 87), (0, 4), (False, True)):
            row = dict(driver=opts.driver, format=fmt, effect=effect, draw=draw,
                       width=opts.width, height=opts.height, readback=not opts.no_readback, frames=[])
            try:
                probe(opts, fmt, effect, draw, row)
                failed |= not all(frame["ok"] for frame in row["frames"])
            except (RuntimeError, OSError) as exc:
                row["error"] = str(exc)
                failed = True
            stream.write(json.dumps(row) + "\n")
            stream.flush()
            if "error" in row:
                break
    return int(failed)


if __name__ == "__main__":
    if sys.platform != "win32" or c.sizeof(P) != 8:
        sys.exit("Windows x64 required")
    user = c.WinDLL("user32", winmode=0x800)
    bind(user, "SetProcessDPIAware", I)()
    wc = WindowClass()
    wc.name = "D3D11PresentProbe"
    wc.proc = c.cast(user.DefWindowProcW, P)
    wc.instance = bind(c.WinDLL("kernel32", winmode=0x800), "GetModuleHandleW", P, P)(None)
    if not bind(user, "RegisterClassW", c.c_ushort, P)(c.byref(wc)):
        sys.exit("RegisterClassW failed")
    show_window = bind(user, "SetWindowPos", I, P, P, I, I, I, I, U)
    update = bind(user, "UpdateWindow", I, P)
    make_window = bind(user, "CreateWindowExW", P, U, c.c_wchar_p, c.c_wchar_p,
                       U, I, I, I, I, P, P, P, P)
    destroy = bind(user, "DestroyWindow", I, P)
    get_dc = bind(user, "GetDC", P, P)
    release_dc = bind(user, "ReleaseDC", I, P, P)
    to_screen = bind(user, "ClientToScreen", I, P, P)
    window_at = bind(user, "WindowFromPoint", P, c.c_int64)
    get_pixel = bind(c.WinDLL("gdi32", winmode=0x800), "GetPixel", U, P, I, I)
    flush = bind(c.WinDLL("dwmapi", winmode=0x800), "DwmFlush", I)
    create_device = bind(c.WinDLL("d3d11", winmode=0x800), "D3D11CreateDeviceAndSwapChain",
                         I, P, U, P, U, P, U, U, P, P, P, P, P)
    compile_shader = bind(c.WinDLL("d3dcompiler_47", winmode=0x800), "D3DCompile",
                          I, c.c_char_p, c.c_size_t, P, P, P, c.c_char_p, c.c_char_p,
                          U, U, P, P)
    sys.exit(main())
