//! Windows and the monitors of the card ([`crate::screens`]): which ones there are, what they can show together, and which
//! surface they show. A "source" of Windows is a picture, a "target" is a monitor, and a VidPn says which target shows which
//! source with which modes.
//!
//! Without `Screens` (a card without outputs, or of a family whose display engine this driver does not know yet) the calls
//! answer as for a card that only renders.

use super::*;
use crate::screens::{Card, Screens, Want};
use core::sync::atomic::AtomicPtr;
use nv_win_core::gpu::display::evo::{self, Area, View, HEADS};
use nv_win_core::gpu::display::gamma::{self, Ramp};
use nv_win_core::gpu::display::pointer::Picture;
use nv_win_core::gpu::display::timing::Timing;

/// The first target. Output `i` is target `TARGETS + i`.
const TARGETS: u32 = 0x100;

/// STATUS_GRAPHICS_NO_RECOMMENDED_FUNCTIONAL_VIDPN and STATUS_GRAPHICS_NO_RECOMMENDED_VIDPN_TOPOLOGY: Windows chooses.
pub(super) const YOU_CHOOSE: NtStatusRaw = 0xc01e_0323_u32 as i32;
pub(super) const YOU_CHOOSE_PATHS: NtStatusRaw = 0xc01e_031a_u32 as i32;
/// STATUS_MONITOR_NO_DESCRIPTOR and STATUS_MONITOR_NO_MORE_DESCRIPTOR_DATA.
pub(super) const NO_EDID: NtStatusRaw = 0xc01d_0001_u32 as i32;
const NO_MORE_EDID: NtStatusRaw = 0xc01d_0008_u32 as i32;
const FAILED: NtStatusRaw = NtStatus::UNSUCCESSFUL.raw();
const SUCCESS: NtStatusRaw = NtStatus::SUCCESS.raw();

/// `D3DDDIFMT_A8R8G8B8`, `D3DKMDT_CB_SCRGB`, `D3DKMDT_PVAM_DIRECT`.
const A8R8G8B8: u32 = 21;
const COLOURS: u32 = 3;
const DIRECT: u32 = 1;

/// The place of the monitors in the adapter. Null: there are none.
#[derive(Default)]
pub struct Place(AtomicPtr<Screens>);

impl Place {
    /// # Safety
    /// Whoever changes them has the lock of GSP-RM. The rest is for every IRQL.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get(&self) -> Option<&mut Screens> {
        unsafe { self.0.load(Ordering::Acquire).as_mut() }
    }

    pub fn is_empty(&self) -> bool {
        self.0.load(Ordering::Acquire).is_null()
    }
}

fn target(output: usize) -> u32 {
    TARGETS + output as u32
}

fn output(target: u32) -> usize {
    target.wrapping_sub(TARGETS) as usize
}

/// Runs `job` with GSP-RM and the monitors. PASSIVE_LEVEL.
fn with<T>(
    ctx: &mut WddmAdapterContext,
    job: impl FnOnce(&mut Screens, &mut Card<'_>) -> T,
) -> Option<T> {
    let _owner = GspLockGuard::acquire(&ctx.gsp_lock);
    let screens = unsafe { ctx.screens.get() }?;
    let gsp = unsafe { ctx.gsp_session.as_mut() }.filter(|gsp| gsp.ready)?;
    let (bar0, own) = (&mut ctx.bar0_map, &ctx.shared.own);
    Some(job(screens, &mut Card { gsp, bar0, own }))
}

/// Takes the monitors, when GSP-RM runs on a Turing card. PASSIVE_LEVEL.
#[inline(never)]
pub(super) fn open(ctx: &mut WddmAdapterContext) {
    let turing = ctx
        .adapter
        .identity
        .is_some_and(|i| i.arch_family == ArchFamily::Turing);
    if !turing || !ctx.screens.is_empty() {
        return;
    }
    let _owner = GspLockGuard::acquire(&ctx.gsp_lock);
    let Some(gsp) = (unsafe { ctx.gsp_session.as_mut() }).filter(|gsp| gsp.ready) else {
        return;
    };
    let (bar0, own) = (&mut ctx.bar0_map, &ctx.shared.own);
    let screens = Screens::open(&mut Card { gsp, bar0, own });
    ctx.screens.0.store(screens, Ordering::Release);
}

/// Gives them back: before GSP-RM ends or sleeps, and with the interrupts off. PASSIVE_LEVEL.
pub(super) fn close(ctx: &mut WddmAdapterContext) {
    let _owner = GspLockGuard::acquire(&ctx.gsp_lock);
    let screens = ctx.screens.0.swap(null(), Ordering::AcqRel);
    if let Some(gsp) = unsafe { ctx.gsp_session.as_mut() } {
        let (bar0, own) = (&mut ctx.bar0_map, &ctx.shared.own);
        unsafe { Screens::close(screens, &mut Card { gsp, bar0, own }) };
    }
}

fn null<T>() -> *mut T {
    core::ptr::null_mut()
}

/// How many pictures and how many outputs there are, for the end of `DxgkDdiStartDevice`. The picture of the firmware belongs
/// to this driver from here on.
pub(super) fn counts(ctx: &WddmAdapterContext) -> Option<(u32, u32)> {
    /// `DxgkCbAcquirePostDisplayOwnership`
    const ACQUIRE: usize = 0xd8;
    let screens = unsafe { ctx.screens.get() }?;
    let mut info = [0u32; 10];
    let status = unsafe { callback(ctx, ACQUIRE) }.map_or(-1, |call| {
        type Acquire = unsafe extern "system" fn(Handle, *mut u32) -> NtStatusRaw;
        let call = unsafe { core::mem::transmute::<Pvoid, Acquire>(call) };
        unsafe { call(ctx.dxgk_interface.device_handle, info.as_mut_ptr()) }
    });
    // `ScrPost`: status, width and height, pitch and format, where the picture is.
    klog::record(
        b"ScrPost",
        u64::from(status as u32),
        u64::from(info[0]) << 32 | u64::from(info[1]),
        u64::from(info[2]) << 32 | u64::from(info[3]),
        u64::from(info[5]) << 32 | u64::from(info[4]),
    );
    Some((HEADS as u32, screens.outputs().len() as u32))
}

/// A function of `DXGKRNL_INTERFACE` behind what [`DxgkInterface`] knows.
unsafe fn callback(ctx: &WddmAdapterContext, at: usize) -> Option<Pvoid> {
    let known = ctx.late_callbacks.iter().find(|(place, _)| *place == at)?.1;
    (!known.is_null()).then_some(known)
}

/// The callbacks that [`callback`] knows: `DxgkCbAcquirePostDisplayOwnership`, `DxgkCbIndicateConnectorChange`.
///
/// # Safety
/// `interface` as `DxgkDdiStartDevice` gets it.
pub(super) unsafe fn late_callbacks(interface: *const DxgkInterface) -> [(usize, Pvoid); 2] {
    let size = unsafe { (*interface).size } as usize;
    [0xd8, 0x150].map(|at| {
        let there = at + size_of::<Pvoid>() <= size;
        let read = || unsafe {
            interface
                .cast::<u8>()
                .add(at)
                .cast::<Pvoid>()
                .read_unaligned()
        };
        (at, if there { read() } else { null() })
    })
}

/// `DxgkDdiQueryChildRelations`: every output is a child.
pub(super) fn children(screens: &Screens, out: &mut [u8]) {
    for (i, o) in screens.outputs().iter().enumerate() {
        let Some(child) = out.get_mut(i * 0x1c..(i + 1) * 0x1c) else {
            return;
        };
        // TypeVideoOutput, its technology, no orientation, no SDTV, HpdAwarenessInterruptible, no ACPI id, target.
        let words = [1, o.technology, 1, 0, 4, 0, target(i)];
        for (to, word) in child.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            to.copy_from_slice(&u32::to_le_bytes(word));
        }
    }
}

pub(super) fn is_connected(screens: &Screens, uid: u32) -> bool {
    screens
        .outputs()
        .get(output(uid))
        .is_some_and(|o| o.connected)
}

/// `DxgkDdiQueryDeviceDescriptor`: a part of the EDID.
pub(super) fn edid(screens: &Screens, uid: u32, from: usize, out: &mut [u8]) -> NtStatusRaw {
    let Some(o) = screens
        .outputs()
        .get(output(uid))
        .filter(|o| o.edid_bytes != 0)
    else {
        return NO_EDID;
    };
    let Some(rest) = o.edid[..o.edid_bytes]
        .get(from..)
        .filter(|rest| !rest.is_empty())
    else {
        return NO_MORE_EDID;
    };
    for (to, byte) in out.iter_mut().zip(rest) {
        *to = *byte;
    }
    SUCCESS
}

/// `DxgkDdiDisplayDetectControl`: looks which monitors are there, and tells Windows that there is something to ask for.
pub(super) fn detect(ctx: &mut WddmAdapterContext, request: u32) -> NtStatusRaw {
    const POLL_ONE: u32 = 1;
    const POLL_ALL: u32 = 2;
    let (uid, kind) = (request & 0xff_ffff, request >> 24 & 0xf);
    klog::record(
        b"Detect",
        u64::from(uid),
        u64::from(kind),
        u64::from(request >> 28 & 1),
        0,
    );
    if !matches!(kind, POLL_ONE | POLL_ALL) {
        return SUCCESS;
    }
    with(ctx, |screens, card| {
        screens.look(card);
        let all = (1u32 << screens.outputs().len()) - 1;
        let asked = if kind == POLL_ALL {
            all
        } else {
            all & 1u32.checked_shl(output(uid) as u32).unwrap_or(0)
        };
        screens.news.fetch_or(asked, Ordering::AcqRel);
    });
    indicate(ctx);
    SUCCESS
}

/// Tells Windows about monitors that have come or gone. From a thread of the driver, at PASSIVE_LEVEL. It does not wait for
/// others: who holds the lock may wait for this thread.
pub(super) fn hear(ctx: &mut WddmAdapterContext) {
    let changed = {
        let Some(_owner) = GspLockGuard::try_acquire(&ctx.gsp_lock) else {
            return;
        };
        let Some(screens) = (unsafe { ctx.screens.get() }) else {
            return;
        };
        let Some(gsp) = (unsafe { ctx.gsp_session.as_mut() }) else {
            return;
        };
        if !gsp.take_hotplug() {
            return;
        }
        let (bar0, own) = (&mut ctx.bar0_map, &ctx.shared.own);
        let changed = screens.look(&mut Card { gsp, bar0, own });
        let news = (0..screens.outputs().len())
            .filter(|&i| screens.outputs()[i].id & changed != 0)
            .fold(0, |news, i| news | 1 << i);
        screens.news.fetch_or(news, Ordering::AcqRel);
        changed
    };
    // `ScrHear`: the outputs that have changed.
    klog::record(b"ScrHear", u64::from(changed), 0, 0, 0);
    if changed != 0 {
        indicate(ctx);
    }
}

/// `DxgkCbIndicateConnectorChange`: Windows calls `DxgkDdiQueryConnectionChange` until there is nothing new.
fn indicate(ctx: &WddmAdapterContext) {
    if let Some(call) = unsafe { callback(ctx, 0x150) } {
        type Indicate = unsafe extern "system" fn(Handle) -> NtStatusRaw;
        let call = unsafe { core::mem::transmute::<Pvoid, Indicate>(call) };
        let status = unsafe { call(ctx.dxgk_interface.device_handle) };
        klog::record(b"Indicate", u64::from(status as u32), 0, 0, 0);
    }
}

/// `DXGK_CONNECTION_CHANGE`: number, target and status, technology.
fn change(screens: &Screens, i: usize, status: u32) -> [u64; 3] {
    let number = screens.change.fetch_add(1, Ordering::AcqRel) + 1;
    let technology = screens.outputs().get(i).map_or(0, |o| o.technology);
    [
        number,
        u64::from(technology) << 32 | u64::from(target(i) | status << 24),
        0,
    ]
}

/// `DxgkDdiQueryConnectionChange`: one thing after the other.
///
/// # Safety
/// `out` has room for a `DXGK_CONNECTION_CHANGE`.
pub(super) unsafe fn next_change(screens: &Screens, out: *mut [u64; 3]) {
    const GONE: u32 = 8; // MonitorStatusDisconnected
    const THERE: u32 = 10; // MonitorStatusConnected
    let news = screens.news.load(Ordering::Acquire);
    let mut answer = [0; 3];
    if news != 0 {
        let i = news.trailing_zeros() as usize;
        screens.news.fetch_and(!(1 << i), Ordering::AcqRel);
        let connected = screens.outputs().get(i).is_some_and(|o| o.connected);
        answer = change(screens, i, if connected { THERE } else { GONE });
    }
    klog::record(b"ConnChg", u64::from(news), answer[1], answer[0], 0);
    unsafe { out.write_unaligned(answer) };
}

/// The functions that Windows gives for a VidPn, by their place in the tables of `d3dkmddi.h`.
#[derive(Clone, Copy)]
struct Table(*const Pvoid);

type Call1 = unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw;
type Call2 = unsafe extern "system" fn(Pvoid, Pvoid, Pvoid) -> NtStatusRaw;
type Call3 = unsafe extern "system" fn(Pvoid, usize, Pvoid, Pvoid) -> NtStatusRaw;

impl Table {
    /// # Safety
    /// The function at `at` takes a handle and `a`.
    unsafe fn call(self, at: usize, handle: Pvoid, a: Pvoid) -> NtStatusRaw {
        unsafe { core::mem::transmute::<Pvoid, Call1>(*self.0.add(at))(handle, a) }
    }

    /// # Safety
    /// The function at `at` takes a handle, `a` and `b`.
    unsafe fn call2(self, at: usize, handle: Pvoid, a: Pvoid, b: Pvoid) -> NtStatusRaw {
        unsafe { core::mem::transmute::<Pvoid, Call2>(*self.0.add(at))(handle, a, b) }
    }

    /// # Safety
    /// The function at `at` takes a handle, the id `id`, `a` and `b`.
    unsafe fn call3(self, at: usize, handle: Pvoid, id: u32, a: Pvoid, b: Pvoid) -> NtStatusRaw {
        unsafe { core::mem::transmute::<Pvoid, Call3>(*self.0.add(at))(handle, id as usize, a, b) }
    }
}

/// A call that Windows refused, with what it was about.
fn refused(tag: &[u8], status: NtStatusRaw, about: (u32, u32)) {
    if status < 0 {
        klog::record(
            tag,
            u64::from(status as u32),
            u64::from(about.0),
            u64::from(about.1),
            0,
        );
    }
}

struct VidPn {
    handle: Pvoid,
    table: Table,
}

/// A path: which source goes to which target.
#[derive(Clone, Copy, Default)]
struct Path {
    source: u32,
    target: u32,
    /// `D3DKMDT_VIDPN_PRESENT_PATH_SCALING`
    scaling: u32,
}

impl Path {
    fn view(&self, screens: &Screens, from: (u32, u32), whole: (u32, u32)) -> Option<View> {
        View::new(from, whole, self.scaling, screens.widest)
    }
}

/// Which of the two mode sets of a path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Source,
    Target,
}

/// A set of modes of one side of a path. Goes back to Windows at the end.
struct Set<'a> {
    of: &'a VidPn,
    side: Side,
    handle: Pvoid,
    table: Table,
    /// Made by us and not yet assigned, or acquired.
    held: bool,
}

/// What a mode is about: the size of the picture and, for a target, the whole timing.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Pinned {
    size: (u32, u32),
    total: (u32, u32),
    clock: u64,
}

const PATHS: usize = 8;

impl VidPn {
    fn new(ctx: &WddmAdapterContext, handle: Pvoid) -> Option<Self> {
        type Query = unsafe extern "system" fn(Pvoid, u32, *mut *const Pvoid) -> NtStatusRaw;
        let query = ctx.dxgk_interface.dxgk_cb_query_vid_pn_interface;
        if handle.is_null() || query.is_null() {
            return None;
        }
        let mut table = core::ptr::null();
        let status = unsafe { core::mem::transmute::<Pvoid, Query>(query)(handle, 1, &mut table) };
        (status >= 0 && !table.is_null()).then_some(Self {
            handle,
            table: Table(table),
        })
    }

    /// Calls `job` with every path and what Windows holds of it. False when a call failed.
    fn each_path(&self, mut job: impl FnMut(Path, Pvoid, Pvoid, Table)) -> bool {
        const GET_TOPOLOGY: usize = 1;
        const FIRST: usize = 5;
        const NEXT: usize = 6;
        const RELEASE: usize = 8;
        let (mut topology, mut table) = (null::<c_void>(), core::ptr::null::<Pvoid>());
        let status = unsafe {
            self.table.call2(
                GET_TOPOLOGY,
                self.handle,
                (&raw mut topology).cast(),
                (&raw mut table).cast(),
            )
        };
        if status < 0 || table.is_null() {
            return false;
        }
        let table = Table(table);
        let mut at = null::<c_void>();
        let mut status = unsafe { table.call(FIRST, topology, (&raw mut at).cast()) };
        for _ in 0..64 {
            // Also when there is no more: a success with another code.
            if status < 0 || at.is_null() || status != SUCCESS {
                return status >= 0;
            }
            let [source, target, _, scaling] = unsafe { at.cast::<[u32; 4]>().read_unaligned() };
            let path = Path {
                source,
                target,
                scaling,
            };
            job(path, topology, at, table);
            let mut next = null::<c_void>();
            status = unsafe { table.call2(NEXT, topology, at, (&raw mut next).cast()) };
            unsafe { table.call(RELEASE, topology, at) };
            at = next;
        }
        false
    }

    fn paths(&self) -> Option<([Path; PATHS], usize)> {
        let (mut list, mut count) = ([Path::default(); PATHS], 0);
        let fine = self.each_path(|path, _, _, _| {
            if let Some(slot) = list.get_mut(count) {
                *slot = path;
            }
            count += 1;
        });
        (fine && count <= PATHS).then_some((list, count))
    }

    fn acquire(&self, side: Side, id: u32) -> Option<Set<'_>> {
        self.set(side, id, if side == Side::Source { 2 } else { 7 })
    }

    fn create(&self, side: Side, id: u32) -> Option<Set<'_>> {
        self.set(side, id, if side == Side::Source { 4 } else { 9 })
    }

    fn set(&self, side: Side, id: u32, function: usize) -> Option<Set<'_>> {
        let (mut handle, mut table) = (null::<c_void>(), core::ptr::null::<Pvoid>());
        let status = unsafe {
            self.table.call3(
                function,
                self.handle,
                id,
                (&raw mut handle).cast(),
                (&raw mut table).cast(),
            )
        };
        refused(b"VpSet", status, (function as u32, id));
        (status >= 0 && !table.is_null()).then_some(Set {
            of: self,
            side,
            handle,
            table: Table(table),
            held: true,
        })
    }

    fn pinned(&self, side: Side, id: u32) -> Option<Pinned> {
        self.acquire(side, id)?.pinned()
    }
}

impl Drop for Set<'_> {
    fn drop(&mut self) {
        if self.held {
            let release = if self.side == Side::Source { 3 } else { 8 };
            unsafe { self.of.table.call(release, self.of.handle, self.handle) };
        }
    }
}

impl Set<'_> {
    fn pinned(&self) -> Option<Pinned> {
        const ACQUIRE_PINNED: usize = 3;
        const RELEASE: usize = 4;
        let mut mode = null::<c_void>();
        let status = unsafe {
            self.table
                .call(ACQUIRE_PINNED, self.handle, (&raw mut mode).cast())
        };
        if status != SUCCESS || mode.is_null() {
            return None;
        }
        let word = |at: usize| unsafe { mode.cast::<u8>().add(at).cast::<u32>().read_unaligned() };
        let pair = |at| (word(at), word(at + 4));
        let pinned = match self.side {
            Side::Source => Pinned {
                size: pair(8),
                total: (0, 0),
                clock: 0,
            },
            Side::Target => Pinned {
                size: pair(0x14),
                total: pair(0xc),
                clock: u64::from(word(0x30)) | u64::from(word(0x34)) << 32,
            },
        };
        unsafe { self.table.call(RELEASE, self.handle, mode) };
        Some(pinned)
    }

    /// Adds a mode whose words `write` sets. One that is there already is fine.
    fn add(&self, write: impl FnOnce(ModeWords)) -> bool {
        const RELEASE: usize = 4;
        const CREATE: usize = 5;
        const ADD: usize = 6;
        const ALREADY: NtStatusRaw = 0xc01e_0314_u32 as i32;
        let mut mode = null::<c_void>();
        let status = unsafe { self.table.call(CREATE, self.handle, (&raw mut mode).cast()) };
        if status < 0 || mode.is_null() {
            refused(b"VpMode", status, (CREATE as u32, self.side as u32));
            return false;
        }
        write(ModeWords(mode.cast()));
        let status = unsafe { self.table.call(ADD, self.handle, mode) };
        if status < 0 {
            if status != ALREADY {
                let m = ModeWords(mode.cast());
                refused(b"VpMode", status, (ADD as u32, self.side as u32));
                klog::record(
                    b"VpModeW",
                    m.pair(8),
                    m.pair(16),
                    m.pair(0x20),
                    m.pair(0x38),
                );
            }
            unsafe { self.table.call(RELEASE, self.handle, mode) };
        }
        status >= 0 || status == ALREADY
    }

    /// The set becomes that of `id`.
    fn assign(mut self, id: u32) -> bool {
        type Assign = unsafe extern "system" fn(Pvoid, usize, Pvoid) -> NtStatusRaw;
        let function = if self.side == Side::Source { 5 } else { 10 };
        let call = unsafe { core::mem::transmute::<Pvoid, Assign>(*self.of.table.0.add(function)) };
        let status = unsafe { call(self.of.handle, id as usize, self.handle) };
        refused(b"VpAssign", status, (function as u32, id));
        self.held = status < 0;
        status >= 0
    }
}

/// A mode that Windows has made for us to fill.
struct ModeWords(*mut u8);

impl ModeWords {
    fn pair(&self, at: usize) -> u64 {
        unsafe { self.0.add(at).cast::<u64>().read_unaligned() }
    }

    fn put(&self, at: usize, words: &[u32]) {
        for (i, word) in words.iter().enumerate() {
            unsafe { self.0.add(at + 4 * i).cast::<u32>().write_unaligned(*word) };
        }
    }

    /// `D3DKMDT_VIDPN_SOURCE_MODE`
    fn picture(&self, (width, height): (u32, u32)) {
        const GRAPHICS: u32 = 1;
        let stride = width * 4;
        self.put(
            4,
            &[
                GRAPHICS, width, height, width, height, stride, A8R8G8B8, COLOURS, DIRECT,
            ],
        );
    }

    /// `D3DKMDT_VIDEO_SIGNAL_INFO`, which starts at +8 of a target mode and of a monitor mode. Its divider of the refresh
    /// rate stays 0: with 1 Windows drops the mode.
    fn signal(&self, t: &Timing) {
        const OTHER: u32 = 255;
        const PROGRESSIVE: u32 = 1;
        let (width, height) = (u32::from(t.h.active), u32::from(t.v.active));
        self.put(8, &[OTHER, t.h.total(), t.v.total(), width, height]);
        self.put(0x1c, &[t.clock, t.pixels(), t.clock, t.h.total()]);
        self.put(0x30, &[t.clock, 0, PROGRESSIVE]);
    }

    /// `D3DKMDT_VIDPN_TARGET_MODE`: 8 bits for each colour.
    fn target(&self, t: &Timing, preferred: bool) {
        const RGB_8: u32 = 2 << 2;
        self.signal(t);
        self.put(0x40, &[RGB_8 | if preferred { 1 } else { 2 }]);
    }
}

/// `DxgkDdiIsSupportedVidPn`.
pub(super) fn is_supported(ctx: &WddmAdapterContext, screens: &Screens, handle: Pvoid) -> bool {
    if handle.is_null() {
        return true;
    }
    let Some((paths, count)) = VidPn::new(ctx, handle).and_then(|v| v.paths()) else {
        return false;
    };
    // Each path takes a head.
    count <= HEADS
        && paths[..count]
            .iter()
            .all(|p| output(p.target) < screens.outputs().len())
}

fn size_of_mode(t: &Timing) -> (u32, u32) {
    (u32::from(t.h.active), u32::from(t.v.active))
}

/// `DxgkDdiEnumVidPnCofuncModality`: what the paths can show while what is pinned stays as it is.
pub(super) fn modality(
    ctx: &WddmAdapterContext,
    screens: &Screens,
    handle: Pvoid,
    pivot: (u32, u32, u32),
) -> NtStatusRaw {
    const BY_SOURCE: u32 = 1;
    const BY_TARGET: u32 = 2;
    let (kind, by_source, by_target) = pivot;
    let Some(vidpn) = VidPn::new(ctx, handle) else {
        return FAILED;
    };
    let Some((paths, count)) = vidpn.paths() else {
        return FAILED;
    };
    let paths = &paths[..count];
    for path in paths {
        let Some(o) = screens.outputs().get(output(path.target)) else {
            return FAILED;
        };
        let source = vidpn.pinned(Side::Source, path.source);
        let target = vidpn.pinned(Side::Target, path.target);
        if source.is_none() && !(kind == BY_SOURCE && by_source == path.source) {
            let Some(set) = vidpn.create(Side::Source, path.source) else {
                return FAILED;
            };
            for (i, mode) in o.modes.all().iter().enumerate() {
                let size = size_of_mode(mode);
                let new = !o.modes.all()[..i].iter().any(|m| size_of_mode(m) == size);
                if new
                    && target.is_none_or(|t| path.view(screens, size, t.size).is_some())
                    && !set.add(|m| m.picture(size))
                {
                    return FAILED;
                }
            }
            if !set.assign(path.source) {
                return FAILED;
            }
        }
        if target.is_none() && !(kind == BY_TARGET && by_target == path.target) {
            let Some(set) = vidpn.create(Side::Target, path.target) else {
                return FAILED;
            };
            for (i, mode) in o.modes.all().iter().enumerate() {
                let fits =
                    source.is_none_or(|s| path.view(screens, s.size, size_of_mode(mode)).is_some());
                if fits && !set.add(|m| m.target(mode, i == 0)) {
                    return FAILED;
                }
            }
            if !set.assign(path.target) {
                return FAILED;
            }
        }
    }
    // How the sizes go together, and no rotation, for every path.
    let mut fine = true;
    vidpn.each_path(|ends, topology, path, table| {
        const UPDATE_SUPPORT: usize = 7;
        const SCALING_SUPPORT: usize = 0x10;
        const ROTATION_SUPPORT: usize = 0x18;
        // Identity, and an offset of 0 degrees: dxgkrnl stops the machine (bugcheck 0x113, 0x1c) when no offset is named.
        const NO_ROTATION: u32 = 1 | 1 << 4;
        let size = |side, id| vidpn.pinned(side, id).map(|p| p.size);
        let scaling = View::support(
            size(Side::Source, ends.source),
            size(Side::Target, ends.target),
            screens.widest,
        );
        // What Windows gives is not to be changed. `D3DKMDT_VIDPN_PRESENT_PATH` has 0x168 bytes.
        let mut copy = unsafe { path.cast::<[u32; 0x168 / 4]>().read() };
        for (at, can) in [(SCALING_SUPPORT, scaling), (ROTATION_SUPPORT, NO_ROTATION)] {
            copy[at / 4] = can;
        }
        let status = unsafe { table.call(UPDATE_SUPPORT, topology, copy.as_mut_ptr().cast()) };
        refused(b"VpPath", status, (copy[0], copy[1]));
        fine &= status >= 0;
    });
    if fine {
        SUCCESS
    } else {
        FAILED
    }
}

/// `DxgkDdiRecommendMonitorModes`: the modes of the output, for those that Windows has not found in the EDID itself.
///
/// # Safety
/// `args` is a `DXGKARG_RECOMMENDMONITORMODES`.
pub(super) unsafe fn monitor_modes(screens: &Screens, args: Pvoid) -> NtStatusRaw {
    const RELEASE: usize = 6;
    const CREATE: usize = 4;
    const ADD: usize = 5;
    const DRIVER: u32 = 5;
    let args = args.cast::<Pvoid>();
    let uid = unsafe { args.cast::<u32>().read() };
    let (set, table) = unsafe { (*args.add(1), Table((*args.add(2)).cast())) };
    let Some(o) = screens.outputs().get(output(uid)) else {
        return SUCCESS;
    };
    let mut added = 0u32;
    for t in o.modes.all() {
        let mut mode = null::<c_void>();
        if unsafe { table.call(CREATE, set, (&raw mut mode).cast()) } < 0 || mode.is_null() {
            break;
        }
        let m = ModeWords(mode.cast());
        m.signal(t);
        // Colours, bits of each one, where it comes from, and that it is not the preferred mode.
        m.put(0x40, &[COLOURS, 8, 8, 8, 0, DRIVER, 2]);
        if unsafe { table.call(ADD, set, mode) } < 0 {
            unsafe { table.call(RELEASE, set, mode) };
        } else {
            added += 1;
        }
    }
    klog::record(
        b"MonModes",
        u64::from(uid),
        u64::from(added),
        o.modes.all().len() as u64,
        0,
    );
    SUCCESS
}

/// What the heads have to do for a VidPn. A head that has its target already keeps it.
fn wanted(vidpn: &VidPn, screens: &Screens) -> Option<[Option<Want>; HEADS]> {
    let (paths, count) = vidpn.paths()?;
    let now = screens.wants();
    let mut want: [Option<Want>; HEADS] = [None; HEADS];
    for path in &paths[..count] {
        let i = output(path.target);
        let o = screens.outputs().get(i)?;
        let Some(pinned) = vidpn.pinned(Side::Target, path.target) else {
            continue;
        };
        let mode = o.modes.all().iter().find(|t| {
            size_of_mode(t) == pinned.size
                && (t.h.total(), t.v.total()) == pinned.total
                && u64::from(t.clock) == pinned.clock
        });
        klog::record(
            b"ScrWant",
            u64::from(path.source) << 32 | u64::from(path.target),
            u64::from(pinned.size.0) << 32 | u64::from(pinned.size.1),
            pinned.clock,
            u64::from(mode.is_some()),
        );
        let from = vidpn
            .pinned(Side::Source, path.source)
            .map_or(pinned.size, |s| s.size);
        let view = path.view(screens, from, pinned.size)?;
        // `ScrView`: scaling, size of the desktop, size that it gets.
        klog::record(
            b"ScrView",
            u64::from(path.scaling),
            u64::from(from.0) << 32 | u64::from(from.1),
            u64::from(view.to.0) << 32 | u64::from(view.to.1),
            0,
        );
        let same = now.iter().position(|n| n.is_some_and(|n| n.output == i));
        let free = || (0..HEADS).find(|&h| want[h].is_none() && now[h].is_none());
        let other = || (0..HEADS).find(|&h| want[h].is_none());
        let head = same.or_else(free).or_else(other)?;
        want[head] = Some(Want {
            output: i,
            source: path.source,
            target: path.target,
            mode: *mode?,
            view,
        });
    }
    Some(want)
}

/// `DxgkDdiCommitVidPn` and `DxgkDdiSetTimingsFromVidPn`: the monitors get these modes.
pub(super) fn commit(ctx: &mut WddmAdapterContext, handle: Pvoid) -> bool {
    let began = crate::nt::qpc_us();
    let want = {
        let Some(screens) = (unsafe { ctx.screens.get() }) else {
            return true;
        };
        VidPn::new(ctx, handle).and_then(|vidpn| wanted(&vidpn, screens))
    };
    let ok = want.and_then(|want| with(ctx, |screens, card| screens.set(card, &want)));
    let took = crate::nt::qpc_us().saturating_sub(began);
    klog::record(
        b"ScrSet",
        u64::from(want.is_some()),
        u64::from(ok == Some(true)),
        took,
        0,
    );
    ok == Some(true)
}

/// `DXGKARG_SETTIMINGSFROMVIDPN` and `DXGK_SET_TIMING_PATH_INFO`.
#[repr(C)]
pub(super) struct SetTimings {
    vidpn: Pvoid,
    flags: u32,
    results: *mut u32,
    count: u32,
    paths: *mut PathInfo,
}

#[repr(C)]
struct PathInfo {
    target: u32,
    colours: u32,
    format: u32,
    input: u32,
    output: u32,
    state: [u64; 3],
    diagnosis: u32,
}

const _: () = {
    assert!(offset_of!(SetTimings, results) == 0x10);
    assert!(offset_of!(SetTimings, paths) == 0x20);
    assert!(size_of::<SetTimings>() == 0x28);
    assert!(offset_of!(PathInfo, input) == 0xc);
    assert!(offset_of!(PathInfo, state) == 0x18);
    assert!(size_of::<PathInfo>() == 0x38);
};

/// # Safety
/// `args` as Windows gives it.
pub(super) unsafe fn set_timings(
    ctx: &mut WddmAdapterContext,
    args: &mut SetTimings,
) -> NtStatusRaw {
    const LINK_FAILED: u32 = 13; // LinkConfigurationFailed
    const LINK_READY: u32 = 14; // LinkConfigurationSucceeded
    if !args.results.is_null() {
        unsafe { *args.results = 0 };
    }
    let ok = commit(ctx, args.vidpn);
    let Some(screens) = (unsafe { ctx.screens.get() }) else {
        return SUCCESS;
    };
    for i in 0..args.count as usize {
        let path = unsafe { &mut *args.paths.add(i) };
        klog::record(
            b"SetTim",
            u64::from(path.target),
            u64::from(path.input),
            u64::from(path.format) << 32 | u64::from(path.colours),
            u64::from(args.flags),
        );
        path.output = 0;
        path.diagnosis = 0;
        path.state = change(
            screens,
            output(path.target),
            if ok { LINK_READY } else { LINK_FAILED },
        );
    }
    SUCCESS
}

/// `DxgkDdiSetVidPnSourceAddress`, at any IRQL up to that of the interrupt: no log, no lock. `flags`: bit 1 at once, bit 2 with
/// the next picture.
///
/// # Safety
/// `allocation` lives.
pub(super) unsafe fn show(
    ctx: *mut WddmAdapterContext,
    source: u32,
    segment: u32,
    address: u64,
    allocation: Pvoid,
    now: bool,
) -> bool {
    let (place, bar0) = unsafe { (&(*ctx).screens, &mut *(&raw mut (*ctx).bar0_map)) };
    let Some(screens) = (unsafe { place.get() }) else {
        return true;
    };
    screens.by_kind[0].fetch_add(1, Ordering::Relaxed);
    flip(
        screens, bar0, source, segment, address, allocation, 0, None, now,
    )
}

/// `address` is the one Windows gives: it counts from the start of the video memory, so it already has the `BaseAddress` of the
/// segment in it (seen on the card: the picture was at `address`, and `address` + the base held zeros).
#[allow(clippy::too_many_arguments)]
fn flip(
    screens: &Screens,
    bar0: &mut MappedBar0,
    source: u32,
    segment: u32,
    address: u64,
    allocation: Pvoid,
    name: u64,
    place: Option<(Area, Area)>,
    now: bool,
) -> bool {
    let shape = unsafe { allocation::shape(allocation) };
    screens.note(source, segment, address, shape.as_ref());
    let Some(shape) = shape else {
        return false;
    };
    screens.flip(bar0, source, &shape, address, name, place, now)
}

/// `DXGKARG_SETTARGETGAMMA`
#[repr(C)]
pub struct Gamma {
    target: u32,
    _pad: u32,
    /// `D3DDDI_GAMMARAMP_TYPE`
    kind: u32,
    size: usize,
    ramp: *const u8,
}

const _: () = {
    assert!(offset_of!(Gamma, kind) == 8);
    assert!(offset_of!(Gamma, size) == 0x10);
    assert!(offset_of!(Gamma, ramp) == 0x18);
};

/// `DxgkDdiSetTargetGamma`, at PASSIVE_LEVEL.
///
/// # Safety
/// `gamma` as Windows gives it.
pub(super) unsafe fn set_gamma(ctx: &mut WddmAdapterContext, gamma: &Gamma) -> NtStatusRaw {
    if ctx.screens.is_empty() {
        return SUCCESS;
    }
    let bytes = match gamma::size(gamma.kind) {
        Some(0) => Some(&[][..]),
        Some(size) if size <= gamma.size && !gamma.ramp.is_null() => {
            Some(unsafe { core::slice::from_raw_parts(gamma.ramp, size) })
        }
        _ => None,
    };
    let ramp = bytes.and_then(|bytes| Ramp::new(gamma.kind, bytes));
    let done = ramp.is_some_and(|ramp| {
        with(ctx, |screens, card| {
            screens.set_ramp(card, output(gamma.target), &ramp)
        }) == Some(true)
    });
    // `Gamma`: target, type, bytes, whether it is done.
    klog::record(
        b"Gamma",
        u64::from(gamma.target),
        u64::from(gamma.kind),
        gamma.size as u64,
        u64::from(done),
    );
    if done {
        SUCCESS
    } else {
        FAILED
    }
}

/// `DXGKARG_SETPOINTERSHAPE`
#[repr(C)]
pub struct PointerShape {
    kind: u32,
    width: u32,
    height: u32,
    pitch: u32,
    source: u32,
    pixels: *const u8,
    /// Where it points to. The places that Windows gives are for the upper left corner.
    hot: [u32; 2],
}

/// `DXGKARG_SETPOINTERPOSITION`
#[repr(C)]
pub struct PointerPlace {
    source: u32,
    x: i32,
    y: i32,
    /// Bit 0: visible.
    flags: u32,
}

/// `DxgkDdiSetPointerShape`. After `STATUS_NO_MEMORY`, the answer of 621.47 to all that it cannot do (141895bb1), Windows
/// draws the pointer itself.
///
/// # Safety
/// `shape` as Windows gives it, at PASSIVE_LEVEL.
pub(super) unsafe fn pointer_shape(
    ctx: &mut WddmAdapterContext,
    shape: &PointerShape,
) -> NtStatusRaw {
    const NO_MEMORY: NtStatusRaw = 0xc000_0017_u32 as i32;
    if ctx.screens.is_empty() {
        return SUCCESS;
    }
    const MOST: u32 = nv_win_core::gpu::display::pointer::MOST;
    let sane = shape.width.max(shape.height) <= MOST && shape.pitch <= 4 * MOST;
    let done = sane && !shape.pixels.is_null() && {
        let size = Picture::size(shape.kind, shape.height, shape.pitch);
        let picture = Picture {
            kind: shape.kind,
            width: shape.width,
            height: shape.height,
            pitch: shape.pitch,
            bytes: unsafe { core::slice::from_raw_parts(shape.pixels, size) },
        };
        with(ctx, |screens, card| {
            screens.set_pointer(card, shape.source, &picture)
        }) == Some(true)
    };
    static ASKED: AtomicU32 = AtomicU32::new(0);
    if ASKED.fetch_add(1, Ordering::Relaxed) < 32 {
        // `Pointer`: source << 32 | kind, size, pitch, whether the card shows it.
        klog::record(
            b"Pointer",
            u64::from(shape.source) << 32 | u64::from(shape.kind),
            u64::from(shape.width) << 32 | u64::from(shape.height),
            u64::from(shape.pitch),
            u64::from(done),
        );
    }
    if done {
        SUCCESS
    } else {
        NO_MEMORY
    }
}

/// `DxgkDdiSetPointerPosition`
pub(super) fn pointer_place(ctx: &mut WddmAdapterContext, place: &PointerPlace) {
    if let Some(screens) = unsafe { ctx.screens.get() } {
        let at = (place.flags & 1 != 0).then_some((place.x, place.y));
        screens.place_pointer(&mut ctx.bar0_map, place.source, at);
    }
}

/// `DXGKARG_CHECKMULTIPLANEOVERLAYSUPPORT3`
#[repr(C)]
pub struct Planes {
    count: u32,
    /// `DXGK_MULTIPLANE_OVERLAY_PLANE_WITH_SOURCE2`
    planes: *const *const Plane,
    after_count: u32,
    /// `DXGK_MULTIPLANE_OVERLAY_POST_COMPOSITION_WITH_SOURCE`
    after: *const *const After,
    supported: u32,
    /// Number of the first plane that is not possible.
    failing: u32,
}

#[repr(C)]
struct Plane {
    allocation: Pvoid,
    source: u32,
    layer: u32,
    /// Bits 0 and 1: mirrored.
    flags: u32,
    from: Area,
    to: Area,
    seen: Area,
    rotation: u32,
    blend: u32,
    colours: u32,
}

#[repr(C)]
struct After {
    source: u32,
    finish: Finish,
}

/// `DXGK_MULTIPLANE_OVERLAY_POST_COMPOSITION`: what happens to the picture when its planes are together.
#[repr(C)]
pub struct Finish {
    flags: u32,
    from: Area,
    to: Area,
    rotation: u32,
}

impl Finish {
    fn moves(&self) -> Option<(Area, Area)> {
        (self.from != self.to).then_some((self.from, self.to))
    }

    /// `Ok(None)`: the picture stays as it is. `Err`: the card cannot do it on this head.
    fn view(&self, screens: &Screens, usual: &View) -> Result<Option<View>, ()> {
        if self.flags != 0 || self.rotation != UPRIGHT {
            return Err(());
        }
        let Some((from, to)) = self.moves() else {
            return Ok(None);
        };
        // One scaler: it cannot do this on top of what the mode wants from it.
        if !usual.is_whole() {
            return Err(());
        }
        View::placed(from, to, usual.to, screens.widest)
            .map(Some)
            .ok_or(())
    }
}

/// `D3DDDI_ROTATION_IDENTITY`
const UPRIGHT: u32 = 1;

impl Plane {
    /// The head has one window, which shows a whole surface as big as the desktop: no turning, no blending, and the colours of
    /// SDR. What `finish` wants is done by the head behind it.
    fn is_possible(&self, screens: &Screens, finish: Option<&Finish>) -> bool {
        const MIRRORED: u32 = 3;
        let Some(shape) = (unsafe { allocation::shape(self.allocation) }) else {
            return false;
        };
        let whole = [0, 0, shape.width as i32, shape.height as i32];
        let plain = (self.layer, self.flags & MIRRORED, self.blend, self.colours) == (0, 0, 0, 0);
        let same = [self.from, self.to, self.seen] == [whole; 3];
        let fits = |want: &Want| {
            let view = finish.map_or(Ok(None), |f| f.view(screens, &want.view));
            view.is_ok_and(|v| v.unwrap_or(want.view).from == (shape.width, shape.height))
        };
        let mut heads = screens
            .wants()
            .into_iter()
            .flatten()
            .filter(|want| want.source == self.source)
            .peekable();
        plain
            && same
            && self.rotation == UPRIGHT
            && heads.peek().is_some()
            && heads.all(|want| fits(&want))
            && evo::shows(&shape).is_some()
    }
}

/// `DxgkDdiCheckMultiPlaneOverlaySupport3`: one plane for each source, that the window of its head can show.
///
/// # Safety
/// `args` as Windows gives it, at PASSIVE_LEVEL.
pub(super) unsafe fn check_planes(ctx: &mut WddmAdapterContext, args: &mut Planes) {
    let planes = unsafe { list(args.planes, args.count) };
    let after = unsafe { list(args.after, args.after_count) };
    let failing = with(ctx, |screens, _| {
        let bad = |i: usize| {
            let plane = unsafe { &*planes[i] };
            let twice = planes[..i]
                .iter()
                .any(|p| unsafe { (**p).source } == plane.source);
            let finish = after.iter().map(|a| unsafe { &**a });
            let finish = finish.filter(|a| a.source == plane.source).last();
            twice || !plane.is_possible(screens, finish.map(|a| &a.finish))
        };
        (0..planes.len()).find(|&i| bad(i))
    });
    // Each one belongs to a plane that was looked at.
    let lost = after.iter().any(|a| {
        let source = unsafe { (**a).source };
        !planes.iter().any(|p| unsafe { (**p).source } == source)
    });
    let possible = matches!(failing, Some(None)) && !lost;
    args.supported = u32::from(possible);
    args.failing = failing.flatten().unwrap_or(0) as u32 & 0xf;
    static ASKED: AtomicU32 = AtomicU32::new(0);
    if ASKED.fetch_add(1, Ordering::Relaxed) < 64 {
        // `VpPlanes`: planes << 32 | answer, source << 32 | flags, blend << 32 | colours of the first, how many come after.
        let first = planes.first().map(|p| unsafe { &**p });
        let [a, b] = first.map_or([0; 2], |p| {
            [
                u64::from(p.source) << 32 | u64::from(p.flags),
                u64::from(p.blend) << 32 | u64::from(p.colours),
            ]
        });
        let answer = (planes.len() as u64) << 32 | u64::from(possible);
        klog::record(b"VpPlanes", answer, a, b, after.len() as u64);
    }
}

/// # Safety
/// `at` is null or points to `count` values that stay as long as the result.
unsafe fn list<'a, T>(at: *const T, count: u32) -> &'a [T] {
    if at.is_null() {
        return &[];
    }
    unsafe { core::slice::from_raw_parts(at, count as usize) }
}

/// `DxgkDdiSetVidPnSourceAddressWithMultiPlaneOverlay3`: one plane, which fills the picture. Any IRQL up to that of the
/// interrupt.
///
/// # Safety
/// `args` as Windows gives it.
pub(super) unsafe fn show_planes(
    ctx: *mut WddmAdapterContext,
    args: &mut DxgkArgSetVidPnSourceAddressMpo3,
) {
    let (place, bar0) = unsafe { (&(*ctx).screens, &mut *(&raw mut (*ctx).bar0_map)) };
    let Some(screens) = (unsafe { place.get() }) else {
        return;
    };
    args.output_flags = 0;
    screens.by_kind[1].fetch_add(1, Ordering::Relaxed);
    let source = args.vid_pn_source_id;
    if args.plane_count == 0 || args.planes.is_null() {
        screens.blank(bar0, source);
        return;
    }
    // `DXGK_MULTIPLANE_OVERLAY_PLANE3` and `DXGK_PRIMARYCONTEXTDATA`
    let plane = unsafe { args.planes.read() }.cast::<u8>();
    let word = |at: usize| unsafe { plane.add(at).cast::<u32>().read_unaligned() };
    const ON: u32 = 1;
    const AT_ONCE: u32 = 2;
    let (flags, contexts) = (word(0x10), word(0x1c));
    screens
        .flags
        .store(flags | args.input_flags << 16, Ordering::Relaxed);
    if flags & AT_ONCE != 0 {
        screens.at_once.fetch_add(1, Ordering::Relaxed);
    }
    let name = unsafe { plane.add(8).cast::<u64>().read_unaligned() }; // PresentId
    unsafe { plane.add(0x14).cast::<u32>().write_unaligned(0) };
    if args.plane_count != 1 || contexts == 0 || flags & ON == 0 {
        let about =
            u64::from(args.plane_count) << 48 | u64::from(contexts) << 32 | u64::from(flags);
        screens.refused.store(about, Ordering::Relaxed);
        if flags & ON == 0 {
            screens.blank(bar0, source);
        }
    }
    if contexts == 0 || flags & ON == 0 {
        screens.skip(source, name);
        return;
    }
    let (allocation, segment, address) = unsafe {
        let data = plane
            .add(0x20)
            .cast::<*const *const u8>()
            .read_unaligned()
            .read();
        (
            data.add(8).cast::<Pvoid>().read_unaligned(),
            data.add(0x10).cast::<u16>().read_unaligned(),
            data.add(0x18).cast::<u64>().read_unaligned(),
        )
    };
    let shown = flip(
        screens,
        bar0,
        source,
        u32::from(segment),
        address,
        allocation,
        name,
        unsafe { args.after.as_ref() }.and_then(Finish::moves),
        flags & AT_ONCE != 0,
    );
    if !shown {
        screens.skip(source, name);
    }
}

/// The interrupt of the display engine, at DIRQL.
///
/// # Safety
/// `ctx` is the adapter whose interrupt it is.
pub(super) unsafe fn interrupt(ctx: *mut WddmAdapterContext, bar0: &mut MappedBar0) {
    /// `DXGK_INTERRUPT_CRTC_VSYNC_WITH_MULTIPLANE_OVERLAY2`. Since the driver has planes (`DxgkDdiGetMultiPlaneOverlayCaps`)
    /// Windows does not count flips with the older kinds, and resets the card.
    const VSYNC: u32 = 10;
    /// `DXGK_MULTIPLANE_OVERLAY_VSYNC_INFO2`
    #[repr(C)]
    struct Shown {
        layer: u32,
        name: u64,
        flags: u32,
    }
    let (place, windows) = unsafe { (&(*ctx).screens, &(*ctx).dxgk_interface) };
    let Some(screens) = (unsafe { place.get() }) else {
        return;
    };
    screens.picture_ends(bar0, |target, name| {
        let shown = Shown {
            layer: 0,
            name,
            flags: 0,
        };
        // CrtcVsyncWithMultiPlaneOverlay2: the target at +8, the number of planes at +10h and where they are at +18h.
        let mut data = DxgkArgCbNotifyInterruptData {
            interrupt_type: VSYNC,
            _pad0: 0,
            submission_fence_id: target,
            node_ordinal: 0,
            engine_ordinal: 1,
            _pad1: 0,
            payload_tail: [0; 7],
        };
        data.payload_tail[0] = &raw const shown as u64;
        if let Some(notify) = windows.dxgk_cb_notify_interrupt {
            unsafe { notify(windows.device_handle, &data) };
        }
        if let Some(queue) = windows.dxgk_cb_queue_dpc {
            unsafe { queue(windows.device_handle) };
        }
    });
}
