//! The display engine of Turing (NVDisplay 4.00): what the core channel (class C57Dh) and the window channels (C57Eh) get, the
//! hash table through which they find their memory, and the numbers for a DisplayPort stream.
//!
//! Names and fields from `clc57d.h`, `clc57e.h` and `disp_inst_mem_0300.c` of `NVIDIA/open-gpu-kernel-modules` 620.85.02, the
//! stream numbers from its `dp_watermark.cpp`. The values are those that lit a DisplayPort monitor (60, 144, 200 Hz) and an
//! HDMI monitor (60, 100, 144 Hz) on an RTX 2060 SUPER.

use super::timing::Timing;
use crate::present::Shape;

/// The heads of TU10x. Head `h` shows window `2 * h`.
pub const HEADS: usize = 4;

pub const CORE_CLASS: u32 = 0xc57d;
pub const WINDOW_CLASS: u32 = 0xc57e;
pub const DISPLAY_CLASS: u32 = 0xc570;

/// `PUT` of the channels in BAR0; `GET` follows it.
pub const CORE_USER: u32 = 0x0068_0000;
pub const fn window_user(window: usize) -> u32 {
    0x0069_0000 + window as u32 * 0x1000
}
/// Where a window channel has what it shows now ("armed").
pub const fn window_armed(window: usize, method: u32) -> u32 {
    window_user(window) + 0x800 + method
}
/// The channel for the place of the pointer of head `head` has registers and no push buffer (`clc57a.h`).
pub const POINTER_CLASS: u32 = 0xc57a;
pub const fn pointer_user(head: usize) -> u32 {
    0x006d_8000 + head as u32 * 0x1000
}
/// How many values it can take now, in the lowest six bits.
pub const POINTER_FREE: u32 = 0x008;
pub const POINTER_PLACE: u32 = 0x208;
pub const POINTER_UPDATE: u32 = 0x200;

/// Where the upper left corner of the pointer is, also a bit outside of the picture. `None`: nobody sees it.
pub fn pointer_place(at: Option<(i32, i32)>) -> u32 {
    const AWAY: i32 = -0x1000;
    let (x, y) = at.unwrap_or((AWAY, AWAY));
    let short = |v: i32| u32::from(v.clamp(-0x8000, 0x7fff) as u16);
    xy(short(x), short(y))
}

/// `NV_PDISP_FE_EXCEPT(chn)`: a method that the engine has refused.
pub const fn exception(channel: usize) -> u32 {
    0x0061_1020 + channel as u32 * 12
}
pub const EXCEPTION_RESTART: u32 = 0x9000_0000;
/// Whether its channel waits for that. The highest bit stays after a restart, and a second one would stop the channel for good.
pub const fn is_stopped(exception: u32) -> bool {
    exception >> 28 == 1
}
/// The line that head `head` sends now.
pub const fn raster_line(head: usize) -> u32 {
    0x0061_6330 + head as u32 * 0x800
}
/// `NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING`, `..._STAT_HEAD_TIMING` and `NV_PDISP_FE_EVT_STAT_HEAD_TIMING`.
pub const fn timing_enable(head: usize) -> u32 {
    0x0061_1d80 + head as u32 * 4
}
pub const fn timing_pending(head: usize) -> u32 {
    0x0061_1c00 + head as u32 * 4
}
pub const fn timing_event(head: usize) -> u32 {
    0x0061_1800 + head as u32 * 4
}
/// Its bit for the end of the last line of a picture.
pub const LAST_DATA: u32 = 1 << 1;
/// The vector of the display engine in the interrupt tree: leaf and bit.
pub const VECTOR: (usize, u32) = (4, 1 << 26);

/// Goes on at the start of the push buffer.
pub const JUMP_TO_START: u32 = 0x2000_0000;

/// Methods for one channel, ready to be copied into its push buffer.
pub struct Methods {
    words: [u32; Self::SIZE],
    count: usize,
}

impl Methods {
    pub const SIZE: usize = 112;

    pub const fn new() -> Self {
        Self {
            words: [0; Self::SIZE],
            count: 0,
        }
    }

    pub fn words(&self) -> &[u32] {
        &self.words[..self.count]
    }

    /// `data` for `method` and those behind it.
    fn put(&mut self, method: u32, data: &[u32]) {
        let end = self.count + 1 + data.len();
        if let Some([head, rest @ ..]) = self.words.get_mut(self.count..end) {
            *head = (data.len() as u32) << 18 | method;
            for (to, from) in rest.iter_mut().zip(data) {
                *to = *from;
            }
            self.count = end;
        }
    }
}

impl Default for Methods {
    fn default() -> Self {
        Self::new()
    }
}

const fn xy(x: u32, y: u32) -> u32 {
    y << 16 | x
}

/// Handles in the hash table.
pub const NOTIFIER: u32 = 0xcaf0_e001;
pub const PITCH_MEMORY: u32 = 0xcaf0_e002;
pub const TILED_MEMORY: u32 = 0xcaf0_e003;

/// Notifiers of the core channel, of four words each.
pub const NOTES: u32 = 8;

/// The core channel writes notifier `note` when all this is done.
pub fn core_update(m: &mut Methods, note: u32) {
    m.put(0x208, &[NOTIFIER, 0x1000 | (note % NOTES) << 4]);
    m.put(0x218, &[0, 0]);
    m.put(0x200, &[1]);
}

/// Two tables that change nothing. The composition, without which a head shows no pointer, needs one to turn the numbers of a
/// surface into floating point ones for a window, and one after it to turn them back for a head.
pub const TABLE_ENTRIES: usize = 4 + 1024 + 1;
/// From one to the other, in bytes.
pub const TABLE_BYTES: usize = 0x2100;
/// `DIRECT10`: an entry for each value of ten bits. Four empty ones lead, and the last is there twice.
const TABLE: u32 = (TABLE_ENTRIES as u32) << 8 | 2 << 2;

/// Entry `i` of the table for a window, or for a head: red, green, blue.
pub fn table(for_head: bool, i: usize) -> [u32; 2] {
    let Some(value) = i.checked_sub(4) else {
        return [0; 2];
    };
    let value = value.min(1023) as u32;
    let entry = if for_head { value << 6 } else { half(value) };
    [entry << 16 | entry, entry]
}

/// `value` / 1023 as a 16-bit floating point number.
fn half(value: u32) -> u32 {
    if value == 0 {
        return 0;
    }
    // The value between 1 and 2 with 10 bits behind the point, rounded.
    let less = (0..).find(|by| value << by >= 1023).unwrap_or(0);
    let digits = ((value << less) * 2048 / 1023).div_ceil(2);
    // A value that has become 2 goes on to the exponent.
    ((14 - less) << 10) + digits
}

/// What a head can do after its composition (`NVC573_POSTCOMP_HEAD_HDR_CAPA`), and the pixels of a line that its scaler takes
/// (`CAPD`).
pub const fn scaler(head: usize) -> [u32; 2] {
    let at = 0x64_0680 + head as u32 * 0x20;
    [at, at + 0xc]
}

/// The widest picture that a head can scale with two lines, from the values of [`scaler`]. 0: it has no scaler.
pub const fn widest([can, pixels]: [u32; 2]) -> u32 {
    if can & 1 << 18 == 0 {
        0
    } else {
        pixels & 0xffff
    }
}

/// The size of a desktop, the size that it gets on the monitor, and how far its middle is from that of the monitor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct View {
    pub from: (u32, u32),
    pub to: (u32, u32),
    pub off: (i32, i32),
}

/// `RECT`: left, top, right, bottom.
pub type Area = [i32; 4];

impl View {
    /// `D3DKMDT_VIDPN_PRESENT_PATH_SCALING`. As a bit of what a path supports, each one is `1 << (value - 1)`.
    pub const IDENTITY: u32 = 1;
    pub const CENTERED: u32 = 2;
    pub const STRETCHED: u32 = 3;
    pub const ASPECT: u32 = 4;

    /// A desktop of `from` on a monitor of `whole`, or `None` when the head cannot do that: it only makes pictures larger, for
    /// which its filter of two lines is enough, and only those up to `widest` ([`widest`]). A `scaling` that names nothing
    /// keeps the shape of the picture.
    pub fn new(from: (u32, u32), whole: (u32, u32), scaling: u32, widest: u32) -> Option<Self> {
        let ((w, h), (width, height)) = (from, whole);
        if from == whole {
            return Some(Self {
                from,
                to: whole,
                off: (0, 0),
            });
        }
        let larger = w != 0 && h != 0 && w <= width && h <= height;
        if !larger || w > widest || scaling == Self::IDENTITY {
            return None;
        }
        let to = match scaling {
            Self::CENTERED => from,
            Self::STRETCHED => whole,
            // Even numbers, so that both borders are equal.
            _ if width * h > height * w => ((height * w / h) & !1, height),
            _ => (width, (width * h / w) & !1),
        };
        Some(Self {
            from,
            to,
            off: (0, 0),
        })
    }

    /// The desktop fills the monitor as it is.
    pub fn is_whole(&self) -> bool {
        self.from == self.to && self.off == (0, 0)
    }

    /// The whole desktop, `from`, goes to the place `to` of a monitor of `whole`. `None` when the head cannot do that.
    pub fn placed(from: Area, to: Area, whole: (u32, u32), widest: u32) -> Option<Self> {
        let [left, top, right, bottom] = from;
        let (w, h) = (u32::try_from(right).ok()?, u32::try_from(bottom).ok()?);
        let [x, y, end, under] = to;
        let (width, height) = (i32::try_from(whole.0).ok()?, i32::try_from(whole.1).ok()?);
        let inside = 0 <= x && x < end && end <= width && 0 <= y && y < under && under <= height;
        if (left, top) != (0, 0) || w == 0 || h == 0 || !inside {
            return None;
        }
        let size = ((end - x) as u32, (under - y) as u32);
        let scaled = size != (w, h);
        if size.0 < w || size.1 < h || scaled && w > widest {
            return None;
        }
        // As NVIDIA's open driver counts it.
        let off = (
            (size.0 as i32 - width) / 2 + x,
            (size.1 as i32 - height) / 2 + y,
        );
        Some(Self {
            from: (w, h),
            to: size,
            off,
        })
    }

    /// The three words of the head: size in, size out, place.
    pub const fn words(&self) -> [u32; 3] {
        [
            xy(self.from.0, self.from.1),
            xy(self.to.0, self.to.1),
            xy(self.off.0 as u32 & 0xffff, self.off.1 as u32 & 0xffff),
        ]
    }

    /// The bits of what the path between these sizes supports. `None`: not known yet.
    pub fn support(from: Option<(u32, u32)>, whole: Option<(u32, u32)>, widest: u32) -> u32 {
        const SCALED: u32 = 0b1110;
        match (from, whole) {
            _ if widest == 0 => 1,
            (Some(from), Some(whole)) if from == whole => 1,
            (Some(_), Some(_)) => SCALED,
            _ => SCALED | 1,
        }
    }
}

/// Head `head` sends `t` to the display `id`, from its own window, with the desktop as `view` says. `table`: where
/// its [`table`] is.
pub fn head_on(m: &mut Methods, head: usize, id: u32, t: &Timing, view: &View, table: u64) {
    let at = head as u32 * 0x400;
    let (h, v) = (&t.h, &t.v);
    let corner = |x: u32, y: u32| xy(x - 1, y - 1);
    let (left, top) = (
        u32::from(h.sync) + u32::from(h.back),
        u32::from(v.sync) + u32::from(v.back),
    );
    let (width, height) = (u32::from(h.active), u32::from(v.active));
    // Without its display id GSP-RM leaves the pixel clock as it was.
    m.put(at + 0x2020, &[id]);
    m.put(
        at + 0x2064,
        &[
            xy(h.total(), v.total()),
            corner(u32::from(h.sync), u32::from(v.sync)),
            corner(left, top),
            corner(left + width, top + height),
        ],
    );
    m.put(at + 0x2008, &[0]);
    m.put(at + 0x200c, &[t.clock]);
    m.put(at + 0x2028, &[t.clock]);
    // 24 bits for a pixel.
    const DEPTH: u32 = 0xfc00_0000 | 4 << 4;
    let signs = u32::from(h.negative) << 2 | u32::from(v.negative) << 3;
    m.put(at + 0x2004, &[DEPTH | signs]);
    m.put(at + 0x2014, &[0x11]);
    m.put(at + 0x202c, &[0x0400_0400]);
    // As the usage bounds: room for a pointer of 256 x 256, and larger pictures.
    m.put(at + 0x2030, &[0x1114]);
    m.put(at + 0x2048, &[0]);
    place(m, head, view.words());
    m.put(at + 0x2218, &[0x1_0002]);
    output_table(m, head, table);
    let window = 0x1000 + window_of(head) as u32 * 0x80;
    m.put(window, &[head as u32]);
    m.put(window + 4, &[0x3b7]);
    m.put(window + 0xc, &[0x0400_0400, 0x11_0000 | width]);
}

/// The table at `address` turns the numbers of the composition into those that head `head` sends.
pub fn output_table(m: &mut Methods, head: usize, address: u64) {
    let words = [TABLE | 1, u32::MAX, PITCH_MEMORY, (address >> 8) as u32];
    m.put(0x2280 + head as u32 * 0x400, &words);
}

/// Head `head` shows its desktop at another place: [`View::words`].
pub fn place(m: &mut Methods, head: usize, [from, to, off]: [u32; 3]) {
    let at = head as u32 * 0x400;
    m.put(at + 0x204c, &[from]);
    m.put(at + 0x2058, &[to, off]);
}

/// Ends the methods of the core channel with an update that waits for the next one of the window of `head`, if that one is
/// `tied`: both show in the same picture. It has no notifier.
pub fn core_update_with(m: &mut Methods, head: usize) {
    m.put(0x20c, &[0]);
    m.put(0x218, &[0, 1 << window_of(head)]);
    m.put(0x200, &[1]);
}

/// Head `head` lays this picture over its own: its address and the number of its square ([`super::pointer::square`]).
pub fn pointer(m: &mut Methods, head: usize, picture: Option<(u64, u32)>) {
    const A8R8G8B8: u32 = 0xcf;
    const ENABLE: u32 = 1 << 31;
    // With K1 = 255: the pointer as it is, for Windows has already multiplied it by its alpha, and what is below it times the
    // rest.
    const BLEND: u32 = 7 << 12 | 2 << 8 | 255;
    let (memory, offset, control) = match picture {
        Some((address, square)) => (
            PITCH_MEMORY,
            (address >> 8) as u32,
            ENABLE | square << 8 | A8R8G8B8,
        ),
        None => (0, 0, A8R8G8B8),
    };
    let at = 0x2088 + head as u32 * 0x400;
    // Memory and offset for the left and the right eye, one picture for both, then what it is.
    m.put(at, &[memory, memory, offset, offset, 0, control, BLEND]);
}

pub fn head_off(m: &mut Methods, head: usize) {
    m.put(0x2020 + head as u32 * 0x400, &[0]);
}

/// Which head SOR `sor` gets its picture from.
pub fn sor(m: &mut Methods, sor: u32, head: Option<usize>, protocol: u32) {
    let value = head.map_or(0, |head| 1 << head | protocol << 8);
    m.put(0x300 + sor * 0x20, &[value]);
}

pub const fn window_of(head: usize) -> usize {
    head * 2
}

/// Whether a window can show the surface.
pub fn shows(s: &Shape) -> Option<u32> {
    let format = crate::present::pixel_format(s.format)?;
    let fits = s.samples == 1 && s.pitch & 63 == 0 && s.pitch >> 6 < 0x2000 && s.block[1] == 0;
    // A8R8G8B8 to R5G6B5: the ones that the window has under the same number.
    let known = matches!(format, 0xcf | 0xe6 | 0xd5 | 0xd1 | 0xca | 0xe9 | 0xe8);
    (fits && known && s.block[0] <= 5).then_some(format)
}

/// When a surface comes to the monitor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum When {
    /// In the middle of a picture.
    AtOnce,
    NextPicture,
    /// With the next picture, together with the update of [`core_update_with`], which waits for it.
    Tied,
}

/// Where a head shows the desktop ([`View::words`]): where it is to be, and where it is. Head and window must change together,
/// or the surface does not fit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Desk {
    pub asked: [u32; 3],
    pub placed: [u32; 3],
    /// An update of the core channel waits for the next one of the window.
    pub tied: bool,
}

/// What a channel gets. The answer is whether it had room.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Job {
    /// The head gets a new place, with [`core_update_with`].
    Place([u32; 3]),
    /// The window gets its surface.
    Surface(When),
    /// The window shows nothing; whether the core channel waits for that.
    Black(bool),
}

impl Desk {
    /// Shows the surface at the place that is asked for. False: call this again later.
    pub fn show(&mut self, now: bool, mut give: impl FnMut(Job) -> bool) -> bool {
        if self.placed != self.asked {
            if self.tied {
                // A second update of the core channel would wait for a second one of the window. The surface does not fit into
                // the place before, so black goes with that one.
                self.black(give);
                return false;
            }
            if !give(Job::Place(self.asked)) {
                return false;
            }
            self.placed = self.asked;
            self.tied = true;
        }
        let when = match (self.tied, now) {
            (true, _) => When::Tied,
            (_, true) => When::AtOnce,
            _ => When::NextPicture,
        };
        let sent = give(Job::Surface(when));
        self.tied &= !sent;
        sent
    }

    pub fn black(&mut self, mut give: impl FnMut(Job) -> bool) -> bool {
        let sent = give(Job::Black(self.tied));
        self.tied &= !sent;
        sent
    }
}

/// The window shows the surface at `address` of the video memory, as `when` says. `tables`: where [`table`] is.
pub fn flip(m: &mut Methods, s: &Shape, format: u32, address: u64, tables: u64, when: When) {
    let size = xy(s.width, s.height);
    m.put(0x308, &[if when == When::AtOnce { 0x10 } else { 1 }]);
    let storage = if s.tiled { s.block[0] } else { 0x10 };
    m.put(0x224, &[size, storage, format, s.pitch >> 6]);
    let memory = if s.tiled { TILED_MEMORY } else { PITCH_MEMORY };
    m.put(0x240, &[memory]);
    m.put(0x260, &[(address >> 8) as u32]);
    m.put(0x290, &[0]);
    m.put(0x298, &[size]);
    m.put(0x2a4, &[size, 0x11]);
    // Without a key colour, far behind, and nothing of what is below.
    m.put(0x2ec, &[0xff << 4, 0, 0x11]);
    // The composition works with 16-bit floating point numbers. A surface that has them needs no table.
    const RGBA16F: u32 = 0xca;
    let table = if format == RGBA16F { 0 } else { PITCH_MEMORY };
    m.put(0x440, &[TABLE, table, (tables >> 8) as u32]);
    window_update(m, when == When::Tied);
}

/// The window shows nothing: the head sends black. `tied`: [`When::Tied`].
pub fn blank(m: &mut Methods, tied: bool) {
    m.put(0x308, &[1]);
    m.put(0x240, &[0]);
    window_update(m, tied);
}

fn window_update(m: &mut Methods, tied: bool) {
    m.put(0x21c, &[0]);
    m.put(0x370, &[u32::from(tied), 0]);
    m.put(0x200, &[1]);
}

/// The hash table and the objects of the instance memory.
pub const HASH_SLOTS: usize = 1024;
pub const OBJECTS: u32 = 0x2000;
pub const OBJECT: u32 = 0x20;

/// What an object says about memory.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    Video,
    VideoTiled,
    /// Memory of the PC, with its caches.
    System,
}

pub const fn object(memory: Memory, first: u64, last: u64) -> [u32; 5] {
    const WRITE: u32 = 4;
    let kind = match memory {
        Memory::Video => 1,
        Memory::VideoTiled => 1 | 1 << 20,
        Memory::System => 3,
    };
    [
        kind | WRITE,
        (first >> 8) as u32,
        (first >> 40) as u32,
        (last >> 8) as u32,
        (last >> 40) as u32,
    ]
}

/// The slot where the search for `handle` of channel `channel` begins; it goes on with the next free one.
pub const fn hash(client: u32, handle: u32, channel: u32) -> usize {
    let c = client & 0x3fff;
    let h = (handle ^ handle >> 10 ^ handle >> 20) & 0x3ff;
    ((h ^ ((c & 0xff) << 2 | handle >> 30) ^ ((channel & 15) << 6 | c >> 8) ^ (channel >> 4 & 7))
        & 0x3ff) as usize
}

pub const fn hash_entry(client: u32, handle: u32, channel: u32, object: u32) -> [u32; 2] {
    [
        handle,
        channel << 25 | (object >> 5) << 14 | client & 0x3fff,
    ]
}

/// A DisplayPort link: `rate` in 270 Mbit/s per lane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Link {
    pub rate: u8,
    pub lanes: u8,
}

/// Rates of the links, slowest first. The fastest needs its own patterns for training (HBR3).
const RATES: [u8; 4] = [0x06, 0x0a, 0x14, 0x1e];

/// What the main stream of a link needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stream {
    pub watermark: u32,
    pub h_blank: u32,
    pub v_blank: u32,
}

const BITS: u64 = 24;

impl Link {
    /// Bytes per second and lane.
    const fn bytes(&self) -> u64 {
        self.rate as u64 * 27_000_000
    }

    /// `isModePossibleSST`: a single stream of 24 bits for a pixel with enhanced framing. `None`: too much for the link.
    pub fn stream(&self, t: &Timing) -> Option<Stream> {
        const PRECISION: u64 = 100_000;
        let (lanes, speed, clock) = (u64::from(self.lanes), self.bytes(), u64::from(t.clock));
        if !matches!(lanes, 1 | 2 | 4)
            || speed == 0
            || clock == 0
            || clock * BITS >= 8 * speed * lanes
        {
            return None;
        }
        let (active, blank) = (u64::from(t.h.active), u64::from(t.h.blank()));
        let ratio = clock * BITS * PRECISION / (8 * speed * lanes);
        let unused = ratio * 64 * (PRECISION - ratio) / PRECISION;
        let least = 2 + (2 * (BITS * PRECISION / (8 * lanes)) + unused) / PRECISION;
        if least > 39 || least > active * BITS / (8 * lanes) {
            return None;
        }
        let over = active % lanes;
        let filling = if over == 0 { 0 } else { (lanes - over) * BITS };
        let steering = 3 * 8 * lanes * 2 + 96 + filling;
        let needed = steering * PRECISION / (8 * lanes) * clock / speed / PRECISION + 12;
        let spare = blank.checked_sub(needed)?;
        let (h_less, v_less) = match lanes {
            1 => (9, 39),
            2 => (6, 21),
            _ => (3, 12),
        };
        Some(Stream {
            watermark: least.max(20) as u32,
            h_blank: (spare * speed / clock).saturating_sub(4 + h_less) as u32,
            v_blank: ((active - 40) * speed / clock).saturating_sub(1 + v_less) as u32,
        })
    }

    /// The link for a mode within `self`, the best that both ends can do: HBR2 or less where that is enough.
    pub fn for_mode(&self, t: &Timing) -> Option<Self> {
        let link = |rate| Self {
            rate,
            lanes: self.lanes,
        };
        RATES
            .into_iter()
            .filter(|&rate| rate <= self.rate)
            .map(link)
            .filter(|link| link.stream(t).is_some())
            .max_by_key(|link| (link.rate <= 0x14, link.rate))
    }

    /// From the first bytes of the DPCD (revision, highest rate, lanes).
    pub fn from_dpcd(dpcd: &[u8]) -> Option<Self> {
        let (&rate, &lanes) = (dpcd.get(1)?, dpcd.get(2)?);
        let rate = RATES.into_iter().rfind(|&r| r <= rate)?;
        let lanes = match lanes & 0x1f {
            4.. => 4,
            2 | 3 => 2,
            1 => 1,
            _ => return None,
        };
        Some(Self { rate, lanes })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::super::timing::Axis;
    use super::*;
    use std::vec::Vec;

    fn timing(clock: u32, h: [u16; 4], v: [u16; 4]) -> Timing {
        let axis = |a: [u16; 4], negative| Axis {
            active: a[0],
            front: a[1],
            sync: a[2],
            back: a[3],
            negative,
        };
        Timing {
            clock,
            h: axis(h, false),
            v: axis(v, true),
        }
    }

    fn at_200_hz() -> Timing {
        timing(628_900_000, [2560, 48, 64, 128], [1080, 3, 5, 35])
    }

    /// Method and value of every word.
    const WHOLE: View = View {
        from: (2560, 1080),
        to: (2560, 1080),
        off: (0, 0),
    };

    fn values(m: &Methods) -> Vec<(u32, u32)> {
        let (mut out, mut words) = (Vec::new(), m.words().iter());
        while let Some(&head) = words.next() {
            for i in 0..head >> 18 {
                out.push(((head & 0x3ffff) + 4 * i, *words.next().unwrap()));
            }
        }
        out
    }

    #[test]
    fn a_mode_becomes_the_methods_of_its_head() {
        let mut m = Methods::new();
        head_on(&mut m, 1, 0x2000, &at_200_hz(), &WHOLE, 0);
        sor(&mut m, 1, Some(1), 9);
        core_update(&mut m, 11);
        let v = values(&m);
        let of = |method| v.iter().find(|(m, _)| *m == method).unwrap().1;
        assert_eq!(of(0x2420), 0x2000);
        assert_eq!(of(0x2464), 1123 << 16 | 2800);
        assert_eq!(of(0x2468), 4 << 16 | 63);
        assert_eq!(of(0x246c), 39 << 16 | 191);
        assert_eq!(of(0x2470), 1119 << 16 | 2751);
        assert_eq!(of(0x240c), 628_900_000);
        assert_eq!(of(0x2404), 0xfc00_0048);
        assert_eq!((of(0x1100), of(0x1110)), (1, 0x11_0a00));
        assert_eq!(of(0x320), 2 | 9 << 8);
        assert_eq!(of(0x20c), 0x1030);
        assert_eq!(v.last(), Some(&(0x200, 1)));
    }

    #[test]
    fn a_smaller_desktop_grows() {
        let (hd, wide) = ((1920, 1080), (2560, 1080));
        let to = |from, whole, how| View::new(from, whole, how, 5120).map(|v| v.to);
        assert_eq!(to(hd, wide, View::ASPECT), Some(hd));
        assert_eq!(to(hd, wide, View::STRETCHED), Some(wide));
        assert_eq!(
            to((1280, 720), (2560, 1440), View::ASPECT),
            Some((2560, 1440))
        );
        assert_eq!(to((1280, 1024), hd, View::ASPECT), Some((1350, 1080)));
        assert_eq!(to((1920, 800), hd, View::ASPECT), Some((1920, 800)));
        assert_eq!(to((800, 600), hd, View::CENTERED), Some((800, 600)));
        assert_eq!(to((800, 600), hd, View::IDENTITY), None);
        assert_eq!(to(wide, hd, View::STRETCHED), None);
        assert_eq!(to(hd, hd, View::IDENTITY), Some(hd));
        assert_eq!(View::support(Some(hd), Some(hd), 5120), 1);
        assert_eq!(View::support(Some(hd), Some(wide), 5120), 0xe);
        assert_eq!(View::support(None, Some(wide), 5120), 0xf);
        // What the TU106 says, and a head without a scaler.
        assert_eq!(widest([0x007f_01d0, 0x0a00_1400]), 5120);
        assert_eq!(widest([0x007b_01d0, 0x0a00_1400]), 0);
        assert_eq!(View::new(hd, wide, View::ASPECT, 0), None);
        assert!(View::new(hd, hd, View::ASPECT, 0).is_some());
        assert_eq!(View::support(Some(hd), Some(wide), 0), 1);
    }

    #[test]
    fn a_desktop_goes_where_windows_wants_it() {
        let wide = (2560, 1080);
        let words = |from, to| View::placed(from, to, wide, 5120).map(|v| v.words());
        let hd = [0, 0, 1920, 1080];
        // What Windows 11 asks for with a 1920x1080 desktop on this monitor.
        let middle = [0x0438_0780, 0x0438_0780, 0];
        assert_eq!(words(hd, [320, 0, 2240, 1080]), Some(middle));
        assert_eq!(
            words(hd, [0, 0, 1920, 1080]),
            Some([middle[0], middle[1], 0xfec0])
        );
        assert_eq!(
            words([0, 0, 1280, 540], [0, 0, 2560, 1080]).map(|w| w[1]),
            Some(0x0438_0a00)
        );
        // Part of the desktop, a smaller picture, one that leaves the monitor, one that is empty.
        assert_eq!(words([8, 0, 1920, 1080], [320, 0, 2240, 1080]), None);
        assert_eq!(words(hd, [320, 0, 1600, 720]), None);
        assert_eq!(words(hd, [700, 0, 2620, 1080]), None);
        assert_eq!(words([0; 4], [0; 4]), None);
        // A head without a scaler can still move a desktop.
        assert!(View::placed(hd, [320, 0, 2240, 1080], wide, 0).is_some());
        assert_eq!(
            View::placed([0, 0, 1280, 540], [0, 0, 2560, 1080], wide, 0),
            None
        );
    }

    #[test]
    fn a_new_place_and_its_surface_wait_for_each_other() {
        let mut m = Methods::new();
        core_update_with(&mut m, 1);
        assert_eq!(values(&m), [(0x20c, 0), (0x218, 0), (0x21c, 4), (0x200, 1)]);
        for tied in [false, true] {
            let mut m = Methods::new();
            blank(&mut m, tied);
            assert!(values(&m).contains(&(0x370, u32::from(tied))));
        }
    }

    /// A model of the engine: two channels with little room, whose tied updates only go on together.
    #[derive(Default)]
    struct Engine {
        core: Vec<[u32; 3]>,
        /// The place that the surface is made for (`None`: black), and whether it is tied.
        window: Vec<(Option<[u32; 3]>, bool)>,
        head: [u32; 3],
        surface: Option<[u32; 3]>,
    }

    impl Engine {
        /// `room`: in the core channel and in that of the window.
        fn take(&mut self, job: Job, made_for: [u32; 3], room: [bool; 2]) -> bool {
            match job {
                Job::Place(place) if room[0] => self.core.push(place),
                Job::Surface(when) if room[1] => {
                    self.window.push((Some(made_for), when == When::Tied));
                }
                Job::Black(tied) if room[1] => self.window.push((None, tied)),
                _ => return false,
            }
            true
        }

        fn picture(&mut self) {
            while let Some(&(surface, tied)) = self.window.first() {
                if tied {
                    assert!(!self.core.is_empty(), "the window waits for nothing");
                    self.head = self.core.remove(0);
                }
                self.surface = surface;
                self.window.remove(0);
            }
            assert!(self.surface.is_none_or(|s| s == self.head), "does not fit");
        }
    }

    #[test]
    fn a_desktop_that_moves_never_stops_the_engine() {
        let mut seed = 1u32;
        let mut dice = |sides: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % sides
        };
        for _ in 0..2_000 {
            let mut e = Engine::default();
            let mut desk = Desk {
                asked: [0; 3],
                placed: [0; 3],
                tied: false,
            };
            let mut again = false;
            for _ in 0..60 {
                let room = [dice(3) != 0, dice(3) != 0];
                let what = dice(8);
                if what == 0 {
                    // Windows wants black. The driver only tries once.
                    again = false;
                    desk.black(|job| e.take(job, [0; 3], room));
                } else if what < 5 || again {
                    if what < 5 {
                        desk.asked = [dice(3); 3];
                    }
                    let asked = desk.asked;
                    again = !desk.show(what == 1, |job| e.take(job, asked, room));
                }
                assert!(e.core.len() <= e.window.iter().filter(|w| w.1).count() + 1);
                if dice(2) == 0 {
                    e.picture();
                }
            }
            // With room, two more tries show what was asked for last.
            for _ in 0..3 {
                let asked = desk.asked;
                desk.show(false, |job| e.take(job, asked, [true; 2]));
                e.picture();
            }
            assert_eq!(
                (e.surface, e.head, e.core.len()),
                (Some(desk.asked), desk.asked, 0)
            );
        }
    }

    #[test]
    fn a_whole_update_of_two_heads_has_room() {
        let mut m = Methods::new();
        for head in 0..2 {
            head_on(&mut m, head, 0x100, &at_200_hz(), &WHOLE, 0);
            pointer(&mut m, head, Some((0, 0)));
            sor(&mut m, head as u32, Some(head), 1);
        }
        core_update(&mut m, 0);
        assert_eq!(values(&m).last(), Some(&(0x200, 1)));
    }

    #[test]
    fn a_pointer_belongs_to_its_head() {
        let mut m = Methods::new();
        pointer(&mut m, 1, Some((0x1234_5600, 3)));
        let v = values(&m);
        assert_eq!(v[0], (0x2488, PITCH_MEMORY));
        assert_eq!(v[2], (0x2490, 0x12_3456));
        assert_eq!(v[5], (0x249c, 0x8000_03cf));
        assert_eq!(v[6], (0x24a0, 0x72ff));
        let mut m = Methods::new();
        pointer(&mut m, 0, None);
        assert_eq!(values(&m)[5], (0x209c, 0xcf));
    }

    #[test]
    fn the_tables_change_nothing() {
        let float = |value: usize| table(false, 4 + value)[1];
        assert_eq!(table(false, 3), [0; 2]);
        assert_eq!((float(0), float(1023), float(1024)), (0, 0x3c00, 0x3c00));
        // 512 / 1023 is a bit more than a half.
        assert_eq!(float(512), 0x3801);
        let value = |f: u32| f64::from(1024 + (f & 0x3ff)) / f64::from(1 << (25 - (f >> 10)));
        for i in 1..1024 {
            let exact = i as f64 / 1023.0;
            assert!((value(float(i)) - exact).abs() <= exact / 2047.0, "{i}");
        }
        assert_eq!(table(true, 4 + 1023), [0xffc0_ffc0, 0xffc0]);
    }

    #[test]
    fn a_pointer_may_leave_the_picture() {
        assert_eq!(pointer_place(Some((5, -3))), 0xfffd_0005);
        assert_eq!(pointer_place(Some((1 << 20, 0))), 0x7fff);
        assert_eq!(pointer_place(None), 0xf000_f000);
    }

    #[test]
    fn a_surface_becomes_a_flip() {
        let mut s = Shape {
            format: 0x07,
            width: 2560,
            height: 1080,
            samples: 1,
            tiled: true,
            pitch: 10240,
            block: [4, 0],
        };
        let format = shows(&s).unwrap();
        let mut m = Methods::new();
        flip(&mut m, &s, format, 0x1234_5600, 0x8000, When::NextPicture);
        let v = values(&m);
        let of = |method| v.iter().find(|(m, _)| *m == method).unwrap().1;
        assert_eq!((of(0x228), of(0x22c), of(0x230)), (4, 0xcf, 160));
        assert_eq!((of(0x240), of(0x260)), (TILED_MEMORY, 0x12_3456));
        s.tiled = false;
        let mut m = Methods::new();
        flip(&mut m, &s, format, 0, 0, When::AtOnce);
        let v = values(&m);
        assert!(v.contains(&(0x228, 0x10)) && v.contains(&(0x240, PITCH_MEMORY)));
        assert!(v.contains(&(0x308, 0x10)));
        s.samples = 4;
        assert_eq!(shows(&s), None);
    }

    /// The numbers with which the ASUS monitor ran on the card.
    #[test]
    fn streams_are_those_that_ran() {
        let link = Link {
            rate: 0x14,
            lanes: 4,
        };
        let s = link.stream(&at_200_hz()).unwrap();
        assert_eq!((s.watermark, s.h_blank, s.v_blank), STREAM_200);
        let slow = timing(181_250_000, [2560, 48, 32, 80], [1080, 3, 10, 18]);
        let s = link.stream(&slow).unwrap();
        assert_eq!((s.watermark, s.h_blank, s.v_blank), STREAM_60);
        assert_eq!(
            Link {
                rate: 0x0a,
                lanes: 4
            }
            .stream(&at_200_hz()),
            None
        );
    }
    const STREAM_200: (u32, u32, u32) = (20, 180, 2150);
    const STREAM_60: (u32, u32, u32) = (20, 425, 7494);

    #[test]
    fn the_link_is_hbr2_unless_more_is_needed() {
        let best = Link::from_dpcd(&[0x14, 0x1e, 0xc4]).unwrap();
        assert_eq!(
            best,
            Link {
                rate: 0x1e,
                lanes: 4
            }
        );
        assert_eq!(best.for_mode(&at_200_hz()).unwrap().rate, 0x14);
        let more = timing(1_000_000_000, [3840, 48, 32, 200], [2160, 3, 5, 100]);
        assert_eq!(best.for_mode(&more).unwrap().rate, 0x1e);
        let one = Link {
            rate: 0x06,
            lanes: 1,
        };
        assert_eq!(one.for_mode(&at_200_hz()), None);
        assert_eq!(Link::from_dpcd(&[0x11, 0x0a, 0]), None);
    }

    #[test]
    fn objects_are_found_through_the_hash() {
        assert_eq!(
            hash_entry(0xc1e0_0d15, 0xcaf0_e002, 3, 0x2040)[1],
            3 << 25 | 0x102 << 14 | 0x0d15
        );
        assert_eq!(hash(0xc1e0_0d15, 0xcaf0_e002, 3), 0xf);
        let o = object(Memory::VideoTiled, 0, 0x1_ffff_ffff);
        assert_eq!(o, [0x10_0005, 0, 0, 0x1ff_ffff, 0]);
    }
}
