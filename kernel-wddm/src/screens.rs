//! The monitors of a Turing card: finds them through GSP-RM, sets their modes and shows the surfaces of Windows on them, with
//! the display channels of this driver (`nv_win_core::gpu::display::evo`).
//!
//! Setting a mode asks GSP-RM and waits, so it is for PASSIVE_LEVEL and the owner of `gsp_lock`. A flip and the vertical
//! blank only touch the push buffer and registers: they are for every IRQL.

use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
use crate::gsp_session::GspRuntimeSession;
use crate::hw_exec::{OwnMemory, OwnVram};
use crate::klog;
use crate::nt::{ExAllocatePool2, ExFreePoolWithTag, NVWIN_POOL_TAG, POOL_FLAG_NON_PAGED};
use crate::pci::MappedBar0;
use core::mem::size_of;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use nv_win_abi::NvStatus;
use nv_win_core::gpu::display::evo::{self, Area, Desk, Job, Link, Memory, Methods, View, HEADS};
use nv_win_core::gpu::display::gamma::Ramp;
use nv_win_core::gpu::display::infoframe;
use nv_win_core::gpu::display::pointer::{self, Picture};
use nv_win_core::gpu::display::timing::{Modes, Timing};
use nv_win_core::gpu::MmioAccess;
use nv_win_core::present::Shape;

const CLIENT: u32 = 0xc1e0_0d15;
const DEVICE: u32 = 0xcaf0_d001;
const SUBDEVICE: u32 = 0xcaf0_d002;
/// `NV04_DISPLAY_COMMON`, for the calls about monitors.
const COMMON: u32 = 0xcaf0_d003;
const DISPLAY: u32 = 0xcaf0_d004;
const CHANNEL: u32 = 0xcaf0_d100;
const POINTER: u32 = 0xcaf0_d200;
/// The event that GSP-RM sends when a monitor comes or goes.
pub const HOTPLUG: u32 = 0xcaf0_d300;

const PAGE: usize = 0x1000;
/// Push buffers of the core channel and of one window for each head, then the notifier of the core channel.
const SYSTEM_BYTES: usize = (HEADS + 2) * PAGE;
const NOTIFIER_PAGE: usize = HEADS + 1;
/// Instance memory: the hash table and what it leads to. The tables for the colours come after it.
const INSTANCE_BYTES: u64 = 0x1_0000;
const ALL_BYTES: usize = INSTANCE_BYTES as usize + 2 * evo::TABLE_BYTES;

pub const MAX_OUTPUTS: usize = 8;
pub const EDID_BYTES: usize = 512;

/// What a cable can be plugged into.
pub struct Output {
    /// One bit: the display id of RM.
    pub id: u32,
    pub display_port: bool,
    /// `D3DKMDT_VIDEO_OUTPUT_TECHNOLOGY`
    pub technology: u32,
    pub connected: bool,
    pub edid: [u8; EDID_BYTES],
    pub edid_bytes: usize,
    pub modes: Modes,
    link: Link,
    /// Number of the output driver and its protocol, since the last mode.
    sor: (u32, u32),
}

/// What a head is to send.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Want {
    pub output: usize,
    pub source: u32,
    /// What Windows calls the output.
    pub target: u32,
    pub mode: Timing,
    pub view: View,
}

/// The flag of the processor that lets interrupts come.
const INTERRUPTS: u64 = 1 << 9;

struct Head {
    now: Option<Want>,
    /// Flips reach the window.
    open: AtomicBool,
    /// The source of Windows that this head shows.
    source: AtomicU32,
    /// Its target.
    target: AtomicU32,
    /// Windows wants to hear of every picture.
    notify: AtomicBool,
    /// What Windows calls the last flip and the one on the screen; and what the window calls the surface of the former.
    next: AtomicU64,
    shown: AtomicU64,
    offset: AtomicU32,
    /// The last surface: size, how it is in memory, GPU address.
    last: [AtomicU64; 3],
    /// [`View::words`]: where the desktop is to be, where it is, and where it is when a flip does not name a place.
    asked: [AtomicU32; 3],
    placed: [AtomicU32; 3],
    usual: [AtomicU32; 3],
    /// An update of the core channel waits for the next one of the window.
    tied: AtomicBool,
    pictures: AtomicU32,
    flips: AtomicU32,
    /// The channel had no room for the last surface: the next picture tries again. And how often that was.
    waiting: AtomicBool,
    late: AtomicU32,
    /// Someone changes what the window shows.
    busy: AtomicBool,
}

/// Runs `job` when nobody else has `busy`. Windows flips at any IRQL, also at DIRQL: without interrupts, or a flip could come
/// on this processor in the middle of `job` and wait for ever.
fn alone<T>(busy: &AtomicBool, job: impl FnOnce() -> T) -> T {
    let flags: u64;
    unsafe { core::arch::asm!("pushfq", "pop {}", "cli", out(reg) flags) };
    while busy.swap(true, Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let done = job();
    busy.store(false, Ordering::Release);
    if flags & INTERRUPTS != 0 {
        unsafe { core::arch::asm!("sti", options(nomem, nostack)) };
    }
    done
}

fn keep(slots: &[AtomicU32; 3], words: [u32; 3]) {
    for (slot, word) in slots.iter().zip(words) {
        slot.store(word, Ordering::Relaxed);
    }
}

fn kept(slots: &[AtomicU32; 3]) -> [u32; 3] {
    [0, 1, 2].map(|i: usize| slots[i].load(Ordering::Relaxed))
}

impl Head {
    /// Runs `job` when nobody else changes what the window shows.
    fn alone(&self, job: impl FnOnce()) {
        alone(&self.busy, job);
    }

    fn desk(&self) -> Desk {
        Desk {
            asked: kept(&self.asked),
            placed: kept(&self.placed),
            tied: self.tied.load(Ordering::Relaxed),
        }
    }

    fn keep_desk(&self, desk: &Desk) {
        keep(&self.placed, desk.placed);
        self.tied.store(desk.tied, Ordering::Relaxed);
    }

    /// The end of a picture gives an interrupt while Windows or a waiting surface needs it.
    fn listen(&self, bar0: &mut MappedBar0, h: usize) {
        let on = self.notify.load(Ordering::Acquire) || self.waiting.load(Ordering::Relaxed);
        bar0.write32(evo::timing_enable(h), if on { evo::LAST_DATA } else { 0 });
    }
}

/// The pointer of a source.
struct Pointer {
    /// Room for [`PICTURES`]: a new one is written while the head still shows an old one.
    memory: Option<OwnVram>,
    /// The room of the last one, and for each the update after which no head reads it any more.
    room: usize,
    free: [u32; PICTURES],
    /// Address and square of the one to show.
    picture: Option<(u64, u32)>,
    /// [`evo::pointer_place`]
    place: AtomicU32,
}

/// The gamma ramp of an output.
struct Colours {
    /// Room for two tables: a new one is written while the head still uses the old one.
    memory: Option<OwnVram>,
    room: usize,
    /// For each room the update after which no head reads it any more.
    free: [u32; 2],
    /// The table of now. 0: the one that changes nothing.
    table: u64,
}

/// Windows can change a pointer faster than the monitor shows it. With less room than this the driver would wait for the end of
/// a picture each time, and with it the program that wants to show its next one.
const PICTURES: usize = 4;

/// Bytes of the biggest picture of a pointer.
const POINTER_BYTES: usize = (pointer::MOST * pointer::MOST * 4) as usize;

struct Channel {
    user: u32,
    /// Where the next method goes.
    at: AtomicU32,
}

pub struct Screens {
    system: Option<DmaAllocation>,
    instance: Option<OwnVram>,
    channels: [Channel; HEADS + 1],
    /// Someone writes into the core channel. Who has a head may take it, never the other way round.
    core_busy: AtomicBool,
    slots: [u64; evo::HASH_SLOTS / 64],
    objects: u32,
    heads: [Head; HEADS],
    pointers: [Pointer; HEADS],
    /// For each output.
    ramps: [Colours; MAX_OUTPUTS],
    /// The number of the last update of the core channel, and of the last one known to be done.
    sent: u32,
    done: u32,
    outputs: [Output; MAX_OUTPUTS],
    count: usize,
    /// The widest desktop that the heads can scale. All heads of a Turing card are alike.
    pub widest: u32,
    /// Tells Windows about changes one after the other.
    pub change: AtomicU64,
    /// The first surfaces that Windows wanted to show, for the log: a flip may not write into it.
    seen: [AtomicU64; 4],
    /// Flips by one surface << 32 | by planes, and the last ones that were not possible: how many planes and of what kind.
    pub by_kind: [AtomicU32; 2],
    /// How many of them were to be shown at once, and the flags of the last one.
    pub at_once: AtomicU32,
    pub flags: AtomicU32,
    pub refused: AtomicU64,
    /// Outputs whose state Windows has not heard of yet, a bit for each.
    pub news: AtomicU32,
}

/// GSP-RM and the registers, for as long as the caller has `gsp_lock`.
pub struct Card<'a> {
    pub gsp: &'a mut GspRuntimeSession,
    pub bar0: &'a mut MappedBar0,
    pub own: &'a OwnMemory,
}

fn code(status: Result<NvStatus, NvStatus>) -> u32 {
    status.unwrap_or_else(|error| error).0
}

impl Card<'_> {
    fn ask(&mut self, command: u32, params: &mut [u8]) -> u32 {
        code(
            self.gsp
                .forward_rm_control_obj_live(self.bar0, CLIENT, COMMON, command, params),
        )
    }

    fn internal(&mut self, command: u32, params: &mut [u8]) -> u32 {
        code(self.gsp.forward_rm_control_live(self.bar0, command, params))
    }

    fn alloc(&mut self, parent: u32, object: u32, class: u32, params: &mut [u8]) -> u32 {
        code(
            self.gsp
                .forward_rm_alloc_live(self.bar0, CLIENT, parent, object, class, params),
        )
    }

    /// Some bytes of the DPCD of a monitor (`NV0073_CTRL_CMD_DP_AUXCH_CTRL`).
    fn dpcd_read(&mut self, id: u32, address: u32, out: &mut [u8]) -> bool {
        let mut p = [0u8; 48];
        fill(&mut p, 0, &[0, id, 0, 9, address]);
        fill(&mut p, 36, &[out.len() as u32 - 1]);
        let ok = self.ask(0x73_1341, &mut p) == 0;
        for (to, from) in out.iter_mut().zip(&p[20..36]) {
            *to = if ok { *from } else { 0 };
        }
        ok
    }

    fn dpcd_write(&mut self, id: u32, address: u32, byte: u8) -> bool {
        let mut p = [0u8; 48];
        fill(&mut p, 0, &[0, id, 0, 8, address]);
        p[20] = byte;
        self.ask(0x73_1341, &mut p) == 0
    }
}

fn fill(p: &mut [u8], at: usize, words: &[u32]) {
    for (to, word) in p[at..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        to.copy_from_slice(&word.to_le_bytes());
    }
}

fn word(p: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([p[at], p[at + 1], p[at + 2], p[at + 3]])
}

fn pause(ms: u64) {
    let time = -(ms as i64 * 10_000);
    unsafe { crate::nt::KeDelayExecutionThread(0, 0, &time) };
}

/// Zeroed nonpaged memory that is given back.
struct Scratch(*mut u8, usize);

impl Scratch {
    fn new(bytes: usize) -> Option<Self> {
        let p = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, bytes, NVWIN_POOL_TAG) };
        (!p.is_null()).then_some(Self(p.cast(), bytes))
    }

    fn bytes(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.0, self.1) }
    }

    fn words(&mut self) -> &mut [u32] {
        // The pool gives memory on 16 bytes.
        unsafe { core::slice::from_raw_parts_mut(self.0.cast(), self.1 / 4) }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        unsafe { ExFreePoolWithTag(self.0.cast(), NVWIN_POOL_TAG) };
    }
}

impl Screens {
    /// Takes the display engine. `None`: the card has no outputs, or it did not work, and the driver goes on without monitors.
    /// PASSIVE_LEVEL. [`Screens::close`] ends it.
    #[inline(never)]
    pub fn open(card: &mut Card<'_>) -> *mut Self {
        let raw =
            unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, size_of::<Self>(), NVWIN_POOL_TAG) }
                .cast::<Self>();
        if raw.is_null() {
            return raw;
        }
        // All zero is a value for each of its fields but these.
        let s = unsafe {
            (&raw mut (*raw).system).write(None);
            (&raw mut (*raw).instance).write(None);
            for h in 0..HEADS {
                (&raw mut (*raw).heads[h].now).write(None);
                (&raw mut (*raw).pointers[h]).write(Pointer {
                    memory: None,
                    room: 0,
                    free: [0; PICTURES],
                    picture: None,
                    place: AtomicU32::new(evo::pointer_place(None)),
                });
            }
            for ramp in &mut (*raw).ramps {
                (&raw mut ramp.memory).write(None);
            }
            &mut *raw
        };
        let step = s.start(card);
        s.widest = evo::widest(evo::scaler(0).map(|at| card.bar0.read32(at)));
        // `Screens`: the step that failed or 0, outputs, bits of those with a monitor, widest desktop that can be scaled.
        let bits = s
            .outputs()
            .iter()
            .filter(|o| o.connected)
            .fold(0, |bits, o| bits | o.id);
        klog::record(
            b"Screens",
            u64::from(step),
            s.count as u64,
            u64::from(bits),
            u64::from(s.widest),
        );
        if step == 0 && s.count != 0 {
            return raw;
        }
        unsafe { Self::close(raw, card) };
        core::ptr::null_mut()
    }

    fn start(&mut self, card: &mut Card<'_>) -> u32 {
        let (made, last) = card.gsp.open_client(card.bar0, CLIENT, DEVICE, SUBDEVICE);
        if (code(made), code(last)) != (0, 0) {
            return 1;
        }
        if card.alloc(DEVICE, COMMON, 0x73, &mut []) != 0 {
            return 2;
        }
        // This driver trains the links itself. Without this GSP-RM refuses the calls for it.
        if card.ask(0x73_1365, &mut [0; 4]) != 0 {
            return 3;
        }
        self.find_outputs(card);
        if self.count == 0 {
            return 0;
        }
        // Without it the monitors of now still work.
        let heard = Self::hear_of_monitors(card);
        klog::record(b"ScrPlug", u64::from(heard[0]), u64::from(heard[1]), 0, 0);
        self.system = unsafe { DmaAllocation::alloc_coherent(SYSTEM_BYTES, DEFAULT_DMA_MAX_PHYS) };
        self.instance = OwnVram::alloc(card.own, ALL_BYTES);
        let (Some(system), Some(instance)) = (&self.system, &self.instance) else {
            return 4;
        };
        let (system, instance) = (system.phys_addr(), instance.address());
        if !self.write_tables() {
            return 4;
        }
        let mut p = [0u8; 24];
        p[..8].copy_from_slice(&instance.to_le_bytes());
        p[8..16].copy_from_slice(&INSTANCE_BYTES.to_le_bytes());
        fill(&mut p, 16, &[2, 2]); // ADDR_FBMEM, write-combined
        if card.internal(0x2080_0a49, &mut p) != 0 {
            return 5;
        }
        if card.alloc(DEVICE, DISPLAY, evo::DISPLAY_CLASS, &mut []) != 0 {
            return 6;
        }
        for i in 0..=HEADS {
            let window = evo::window_of(i.wrapping_sub(1) & 3);
            let (class, instance, user) = match i {
                0 => (evo::CORE_CLASS, 0, evo::CORE_USER),
                _ => (evo::WINDOW_CLASS, window as u32, evo::window_user(window)),
            };
            if !open_channel(card, i, class, instance, system + (i * PAGE) as u64) {
                return 7 + i as u32;
            }
            self.channels[i] = Channel {
                user,
                at: AtomicU32::new(0),
            };
            let at = system + (NOTIFIER_PAGE * PAGE) as u64;
            // Windows gives surfaces all over the video memory.
            let end = card.gsp.static_info.fb_length.max(1 << 20) - 1;
            if i == 0 {
                self.bind(0, evo::NOTIFIER, Memory::System, at, at + PAGE as u64 - 1);
                self.bind(0, evo::PITCH_MEMORY, Memory::Video, 0, end);
            } else {
                let channel = 1 + window as u32;
                self.bind(channel, evo::PITCH_MEMORY, Memory::Video, 0, end);
                self.bind(channel, evo::TILED_MEMORY, Memory::VideoTiled, 0, end);
            }
        }
        for h in 0..HEADS as u32 {
            let mut p = [0u8; 16];
            fill(&mut p, 0, &[h]);
            if card.alloc(DISPLAY, POINTER + h, evo::POINTER_CLASS, &mut p) != 0 {
                return 12 + h;
            }
        }
        0
    }

    /// Asks GSP-RM to tell when a monitor comes or goes, as Linux (nouveau) and NVIDIA's open driver do. The two answers.
    fn hear_of_monitors(card: &mut Card<'_>) -> [u32; 2] {
        /// `NV01_EVENT_KERNEL_CALLBACK_EX`
        const CALLBACK: u32 = 0x7e;
        /// `NV01_EVENT_CLIENT_RM`
        const FOR_US: u32 = 0x0400_0000;
        /// `NV2080_NOTIFIERS_HOTPLUG`
        const MONITORS: u32 = 1;
        /// `NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT`
        const EACH_TIME: u32 = 2;
        // `NV0005_ALLOC_PARAMETERS`: client, source, class, what, and a pointer that GSP-RM does not use.
        let mut p = [0u8; 24];
        fill(&mut p, 0, &[CLIENT, 0, CALLBACK, FOR_US | MONITORS]);
        let made = card.alloc(SUBDEVICE, HOTPLUG, CALLBACK, &mut p);
        if made != 0 {
            return [made, u32::MAX];
        }
        // `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION`
        let mut p = [0u8; 20];
        fill(&mut p, 0, &[MONITORS, EACH_TIME]);
        let on =
            card.gsp
                .forward_rm_control_obj_live(card.bar0, CLIENT, SUBDEVICE, 0x2080_0301, &mut p);
        [made, code(on)]
    }

    #[inline(never)]
    fn write_tables(&self) -> bool {
        let (Some(instance), Some(mut scratch)) =
            (&self.instance, Scratch::new(2 * evo::TABLE_BYTES))
        else {
            return false;
        };
        let halves = scratch.words().chunks_mut(evo::TABLE_BYTES / 4);
        for (words, for_head) in halves.zip([false, true]) {
            for (i, entry) in words.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                if i < evo::TABLE_ENTRIES {
                    *entry = evo::table(for_head, i);
                }
            }
        }
        instance.write_words(INSTANCE_BYTES as usize, scratch.words());
        true
    }

    /// Where [`evo::table`] is in the video memory.
    fn tables(&self) -> u64 {
        self.instance.as_ref().map_or(0, OwnVram::address) + INSTANCE_BYTES
    }

    /// Lets channel `channel` use memory under the name `handle`.
    fn bind(&mut self, channel: u32, handle: u32, memory: Memory, first: u64, last: u64) {
        let Some(instance) = &self.instance else {
            return;
        };
        let object = evo::OBJECTS + self.objects * evo::OBJECT;
        self.objects += 1;
        let mut slot = evo::hash(CLIENT, handle, channel);
        while self.slots[slot / 64] >> (slot % 64) & 1 != 0 {
            slot = (slot + 1) % evo::HASH_SLOTS;
        }
        self.slots[slot / 64] |= 1 << (slot % 64);
        instance.write_words(object as usize, &evo::object(memory, first, last));
        let entry = evo::hash_entry(CLIENT, handle, channel, object);
        instance.write_words(slot * 8, &entry);
    }

    /// Gives everything back. The heads go dark.
    ///
    /// # Safety
    /// `s` is from `open`. PASSIVE_LEVEL, nobody else uses it any more.
    pub unsafe fn close(s: *mut Self, card: &mut Card<'_>) {
        if s.is_null() {
            return;
        }
        unsafe { (*s).settle(card.bar0) };
        for h in 0..HEADS {
            unsafe { (*s).turn_off(card, h) };
        }
        for i in 0..=HEADS {
            // GSP-RM would wait a long time for a channel that has stopped at a method.
            let at = evo::exception(if i == 0 { 0 } else { 1 + evo::window_of(i - 1) });
            if evo::is_stopped(card.bar0.read32(at)) {
                card.bar0.write32(at, evo::EXCEPTION_RESTART);
            }
        }
        let status = unsafe { (*s).give_back(card) };
        klog::record(
            b"ScrClose",
            u64::from(status[2]),
            u64::from(status[0]),
            u64::from(status[1]),
            0,
        );
        unsafe {
            core::ptr::drop_in_place(s);
            ExFreePoolWithTag(s.cast(), NVWIN_POOL_TAG);
        }
    }

    /// The heads are off. Pointers and windows go before the core channel. When GSP-RM had to end lit heads with their pointers and
    /// all channels at once, it did not open the core channel again after a sleep (0x56).
    /// The first errors for the pointers and the windows, and the one of the rest.
    fn give_back(&self, card: &mut Card<'_>) -> [u32; 3] {
        let mut first = [0; 2];
        let pointers = (0..HEADS as u32).map(|h| (0, POINTER + h));
        let windows = (1..=HEADS as u32).map(|i| (1, CHANNEL + i));
        for (kind, name) in pointers.chain(windows) {
            let status = code(
                card.gsp
                    .forward_rm_free_live(card.bar0, CLIENT, DISPLAY, name),
            );
            if first[kind] == 0 {
                first[kind] = status;
            }
        }
        let rest = code(card.gsp.forward_rm_free_live(card.bar0, CLIENT, 0, CLIENT));
        [first[0], first[1], rest]
    }

    pub fn outputs(&self) -> &[Output] {
        &self.outputs[..self.count]
    }

    fn find_outputs(&mut self, card: &mut Card<'_>) {
        let mut p = [0u8; 16];
        if card.ask(0x73_0107, &mut p[..12]) != 0 {
            return;
        }
        let supported = word(&p, 4);
        for bit in 0..32 {
            let id = 1u32 << bit;
            if supported & id == 0 || self.count == MAX_OUTPUTS {
                continue;
            }
            // `NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO`: type 2 is a SOR.
            let mut or = [0u8; 0x38];
            fill(&mut or, 0, &[0, id]);
            let status = card.ask(0x73_028b, &mut or);
            let (kind, protocol) = (word(&or, 12), word(&or, 16));
            // `NV0073_CTRL_CMD_SPECIFIC_GET_CONNECTOR_DATA`
            let mut plug = [0u8; 0x48];
            fill(&mut plug, 0, &[0, id]);
            let plug_status = card.ask(0x73_0250, &mut plug);
            // `ScrOut`: id, status << 32 | protocol, kind, connector.
            klog::record(
                b"ScrOut",
                u64::from(id),
                u64::from(status) << 32 | u64::from(protocol),
                u64::from(kind),
                u64::from(plug_status) << 32 | u64::from(word(&plug, 24)),
            );
            let display_port = matches!(protocol, 8 | 9);
            if status != 0 || !(display_port || matches!(protocol, 1 | 2 | 5)) {
                continue;
            }
            let o = &mut self.outputs[self.count];
            o.id = id;
            o.display_port = display_port;
            // DisplayPort (external), DVI or HDMI.
            o.technology = match (display_port, word(&plug, 24)) {
                (true, _) => 10,
                (false, 0x30..=0x3f) => 4,
                _ => 5,
            };
            self.count += 1;
        }
        self.look(card);
    }

    /// Asks which monitors are there now, and reads the EDID of new ones. Returns the bits of the outputs that have changed.
    pub fn look(&mut self, card: &mut Card<'_>) -> u32 {
        let all = self.outputs().iter().fold(0, |bits, o| bits | o.id);
        let mut p = [0u8; 16];
        fill(&mut p, 0, &[0, 0, all, 0]);
        if card.ask(0x73_0108, &mut p) != 0 {
            return 0;
        }
        let there = word(&p, 8);
        let mut changed = 0;
        for o in &mut self.outputs[..self.count] {
            let connected = there & o.id != 0;
            if connected == o.connected {
                continue;
            }
            changed |= o.id;
            o.connected = connected;
            o.edid_bytes = 0;
            if connected {
                o.meet(card);
            }
        }
        changed
    }

    /// Sets the modes of all heads. A head with the mode that it has goes on undisturbed. False when the card refused.
    #[inline(never)]
    pub fn set(&mut self, card: &mut Card<'_>, want: &[Option<Want>; HEADS]) -> bool {
        let mut ok = true;
        for (h, want) in want.iter().enumerate() {
            if self.heads[h].now.is_some() && self.heads[h].now != *want {
                ok &= self.turn_off(card, h);
            }
        }
        for (h, want) in want.iter().enumerate() {
            if let (None, Some(want)) = (self.heads[h].now, want) {
                ok &= self.turn_on(card, h, want);
            }
        }
        ok
    }

    pub fn wants(&self) -> [Option<Want>; HEADS] {
        [0, 1, 2, 3].map(|h: usize| self.heads[h].now)
    }

    #[inline(never)]
    fn turn_off(&mut self, card: &mut Card<'_>, h: usize) -> bool {
        let Some(was) = self.heads[h].now.take() else {
            return true;
        };
        let head = &self.heads[h];
        head.open.store(false, Ordering::Release);
        card.bar0.write32(evo::timing_enable(h), 0);
        if head.tied.load(Ordering::Relaxed) {
            // The core channel waits for this window, so the next update must find room.
            self.drain(card, 1 + h);
        }
        head.alone(|| {
            head.waiting.store(false, Ordering::Relaxed);
            self.show_nothing(card.bar0, h);
        });
        self.drain(card, 1 + h);
        let sor = self.outputs[was.output].sor;
        let mut m = Methods::new();
        evo::sor(&mut m, sor.0, None, sor.1);
        evo::pointer(&mut m, h, None);
        evo::head_off(&mut m, h);
        self.update(card, b"HeadOff", h, &mut m)
    }

    #[inline(never)]
    fn turn_on(&mut self, card: &mut Card<'_>, h: usize, want: &Want) -> bool {
        let o = &mut self.outputs[want.output];
        if !o.prepare(card, h, &want.mode) {
            return false;
        }
        let (id, sor) = (o.id, o.sor);
        o.describe(card.bar0, h, &want.mode);
        let mut m = Methods::new();
        let table = self.output_table(want.output);
        evo::head_on(&mut m, h, id, &want.mode, &want.view, table);
        evo::sor(&mut m, sor.0, Some(h), sor.1);
        let shown = self.pointers.get(want.source as usize);
        evo::pointer(&mut m, h, shown.and_then(|p| p.picture));
        if !self.update(card, b"HeadOn", h, &mut m) {
            return false;
        }
        let head = &mut self.heads[h];
        head.now = Some(*want);
        for slots in [&head.asked, &head.placed, &head.usual] {
            keep(slots, want.view.words());
        }
        head.tied.store(false, Ordering::Relaxed);
        head.source.store(want.source, Ordering::Relaxed);
        head.target.store(want.target, Ordering::Relaxed);
        head.open.store(true, Ordering::Release);
        if head.notify.load(Ordering::Acquire) {
            card.bar0.write32(evo::timing_event(h), evo::LAST_DATA);
            card.bar0.write32(evo::timing_enable(h), evo::LAST_DATA);
        }
        self.move_pointer(card.bar0, h, want.source);
        true
    }

    /// Ends the methods of the core channel with an update, and waits for it.
    fn update(&mut self, card: &mut Card<'_>, tag: &[u8], h: usize, m: &mut Methods) -> bool {
        let done = self.send(card.bar0, m) && self.settle(card.bar0);
        // `HeadOn`, `HeadOff`: head, whether it is done, exception of the core channel and its method.
        klog::record(
            tag,
            h as u64,
            u64::from(done),
            u64::from(card.bar0.read32(evo::exception(0))),
            u64::from(card.bar0.read32(evo::raster_line(h))),
        );
        done
    }

    /// Where the core channel writes that `update` is done.
    fn end_of(&mut self, update: u32) -> Option<*mut u32> {
        let system = self.system.as_mut()?;
        let at = NOTIFIER_PAGE * PAGE + (update % evo::NOTES) as usize * 16;
        Some(unsafe { system.as_mut_ptr().add(at) }.cast())
    }

    /// Ends the methods of the core channel with an update, and does not wait for its end.
    fn send(&mut self, bar0: &mut MappedBar0, m: &mut Methods) -> bool {
        let update = self.sent.wrapping_add(1);
        // The one that had this notifier before.
        self.reach(bar0, update.wrapping_sub(evo::NOTES));
        let Some(note) = self.end_of(update) else {
            return false;
        };
        unsafe { note.write_volatile(0) };
        evo::core_update(m, update);
        let sent = self.push(bar0, 0, m);
        if sent {
            self.sent = update;
        }
        sent
    }

    /// Waits for the last update of the core channel. False when it did not come to its end.
    fn settle(&mut self, bar0: &mut MappedBar0) -> bool {
        self.reach(bar0, self.sent)
    }

    /// Waits for the end of `update`, and so of all before it. False when it did not come.
    fn reach(&mut self, bar0: &mut MappedBar0, update: u32) -> bool {
        if update.wrapping_sub(self.done) as i32 <= 0 {
            return true;
        }
        let Some(note) = self.end_of(update) else {
            return false;
        };
        for _ in 0..200 {
            if unsafe { note.read_volatile() } >> 31 != 0 {
                self.done = update;
                return true;
            }
            if evo::is_stopped(bar0.read32(evo::exception(0))) {
                break;
            }
            pause(5);
        }
        self.done = self.sent;
        // The engine has refused something. It takes nothing more before it goes on, and no update as long as what it does not
        // want is there: a pointer, which comes and goes as Windows likes. GSP-RM would wait for ever for such a channel.
        let why = [0, 4, 8].map(|i| u64::from(bar0.read32(evo::exception(0) + i)));
        klog::record(b"ScrCore", why[0], why[1], why[2], 0);
        if evo::is_stopped(why[0] as u32) {
            bar0.write32(evo::exception(0), evo::EXCEPTION_RESTART);
            let mut m = Methods::new();
            for (h, p) in self.pointers.iter_mut().enumerate() {
                p.picture = None;
                evo::pointer(&mut m, h, None);
            }
            evo::core_update(&mut m, self.sent);
            self.push(bar0, 0, &m);
            pause(20);
        }
        false
    }

    /// The heads of `source` show this pointer from the next picture on. False when they cannot: then they show none.
    #[inline(never)]
    pub fn set_pointer(&mut self, card: &mut Card<'_>, source: u32, picture: &Picture<'_>) -> bool {
        let Some(slot) = self.pointers.get(source as usize) else {
            return false;
        };
        let (had, before) = (slot.picture, slot.room);
        let room = (before + 1) % PICTURES;
        // Has the engine refused one of the last updates?
        let until = if evo::is_stopped(card.bar0.read32(evo::exception(0))) {
            self.sent
        } else {
            slot.free[room]
        };
        let new = if self.reach(card.bar0, until) {
            self.draw(card.own, source as usize, room, picture)
        } else {
            None
        };
        self.pointers[source as usize].picture = new;
        if (had, new) == (None, None) {
            return false;
        }
        let mut m = Methods::new();
        let mut heads = 0;
        for (h, _) in self.of_source(source) {
            evo::pointer(&mut m, h, new);
            heads += 1;
        }
        let sent = heads == 0 || self.send(card.bar0, &mut m);
        self.pointers[source as usize].free[before] = self.sent;
        sent && new.is_some()
    }

    /// Writes the picture into this room of the source.
    fn draw(
        &mut self,
        own: &OwnMemory,
        source: usize,
        room: usize,
        picture: &Picture<'_>,
    ) -> Option<(u64, u32)> {
        let (number, side) = pointer::square(picture.width, picture.height)?;
        let mut scratch = Scratch::new((side * side * 4) as usize)?;
        if !picture.draw(side, scratch.words()) {
            return None;
        }
        let p = &mut self.pointers[source];
        if p.memory.is_none() {
            p.memory = OwnVram::alloc(own, PICTURES * POINTER_BYTES);
        }
        let memory = p.memory.as_ref()?;
        let at = room * POINTER_BYTES;
        memory.write_words(at, scratch.words());
        p.room = room;
        Some((memory.address() + at as u64, number))
    }

    /// The table that the head of this output uses.
    fn output_table(&self, output: usize) -> u64 {
        match self.ramps[output].table {
            0 => self.tables() + evo::TABLE_BYTES as u64,
            table => table,
        }
    }

    /// The output shows its colours through this ramp from the next picture on.
    #[inline(never)]
    pub fn set_ramp(&mut self, card: &mut Card<'_>, output: usize, ramp: &Ramp<'_>) -> bool {
        if output >= self.count {
            return false;
        }
        let before = self.ramps[output].room;
        if let Ramp::Default = ramp {
            self.ramps[output].table = 0;
        } else {
            let room = 1 - before;
            let free = self.ramps[output].free[room];
            if !self.reach(card.bar0, free) || !self.write_ramp(card.own, output, room, ramp) {
                return false;
            }
        }
        let table = self.output_table(output);
        let mut m = Methods::new();
        let shown = self.heads.iter().enumerate();
        let mut heads = 0;
        for (h, _) in shown.filter(|(_, head)| head.now.is_some_and(|now| now.output == output)) {
            evo::output_table(&mut m, h, table);
            heads += 1;
        }
        let sent = heads == 0 || self.send(card.bar0, &mut m);
        self.ramps[output].free[before] = self.sent;
        sent
    }

    fn write_ramp(&mut self, own: &OwnMemory, output: usize, room: usize, ramp: &Ramp<'_>) -> bool {
        let Some(mut scratch) = Scratch::new(evo::TABLE_BYTES) else {
            return false;
        };
        let entries = scratch.words().as_chunks_mut::<2>().0.iter_mut();
        for (i, entry) in entries.take(evo::TABLE_ENTRIES).enumerate() {
            *entry = ramp.entry(i);
        }
        let colours = &mut self.ramps[output];
        if colours.memory.is_none() {
            colours.memory = OwnVram::alloc(own, 2 * evo::TABLE_BYTES);
        }
        let Some(memory) = &colours.memory else {
            return false;
        };
        let at = room * evo::TABLE_BYTES;
        memory.write_words(at, scratch.words());
        colours.table = memory.address() + at as u64;
        colours.room = room;
        true
    }

    /// Moves the pointer of `source`, or takes it away. PASSIVE_LEVEL up to DISPATCH_LEVEL.
    pub fn place_pointer(&self, bar0: &mut MappedBar0, source: u32, at: Option<(i32, i32)>) {
        if let Some(p) = self.pointers.get(source as usize) {
            p.place.store(evo::pointer_place(at), Ordering::Relaxed);
            for (h, _) in self.of_source(source) {
                self.move_pointer(bar0, h, source);
            }
        }
    }

    fn move_pointer(&self, bar0: &mut MappedBar0, h: usize, source: u32) {
        let Some(p) = self.pointers.get(source as usize) else {
            return;
        };
        let user = evo::pointer_user(h);
        let place = p.place.load(Ordering::Relaxed);
        for (method, value) in [(evo::POINTER_PLACE, place), (evo::POINTER_UPDATE, 0)] {
            // Reading the register takes about a microsecond. The engine is ready at once but for a moment after a move.
            if !(0..200).any(|_| bar0.read32(user + evo::POINTER_FREE) & 0x3f != 0) {
                return;
            }
            bar0.write32(user + method, value);
        }
    }

    /// Waits until a channel has read all its methods.
    fn drain(&self, card: &mut Card<'_>, channel: usize) {
        let c = &self.channels[channel];
        for _ in 0..40 {
            if card.bar0.read32(c.user + 4) == c.at.load(Ordering::Relaxed) {
                break;
            }
            pause(2);
        }
        pause(20);
    }

    /// Gives a channel its methods. False when there is no room yet. Any IRQL; one caller at a time for each window.
    fn push(&self, bar0: &mut MappedBar0, channel: usize, m: &Methods) -> bool {
        if channel == 0 {
            alone(&self.core_busy, || self.write(bar0, channel, m))
        } else {
            self.write(bar0, channel, m)
        }
    }

    fn write(&self, bar0: &mut MappedBar0, channel: usize, m: &Methods) -> bool {
        let Some(system) = &self.system else {
            return false;
        };
        let c = &self.channels[channel];
        let page = unsafe { system.as_ptr().add(channel * PAGE) }
            .cast::<u32>()
            .cast_mut();
        let bytes = m.words().len() as u32 * 4;
        let get = bar0.read32(c.user + 4);
        let mut at = c.at.load(Ordering::Relaxed);
        // The engine has not read what lies between GET and here.
        if get > at && at + bytes >= get {
            return false;
        }
        if at + bytes > PAGE as u32 - 16 {
            if get <= bytes && get != at {
                return false;
            }
            unsafe { page.add(at as usize / 4).write_volatile(evo::JUMP_TO_START) };
            at = 0;
        }
        for (i, word) in m.words().iter().enumerate() {
            unsafe { page.add(at as usize / 4 + i).write_volatile(*word) };
        }
        fence(Ordering::SeqCst);
        c.at.store(at + bytes, Ordering::Relaxed);
        bar0.write32(c.user, at + bytes);
        true
    }

    /// Shows a surface on every head of `source`, from the next picture on, and the desktop as `place` says
    /// (which part goes where) or where it usually is. `name`: what Windows calls its address. Any IRQL. False when the window cannot show it.
    #[allow(clippy::too_many_arguments)]
    pub fn flip(
        &self,
        bar0: &mut MappedBar0,
        source: u32,
        shape: &Shape,
        address: u64,
        name: u64,
        place: Option<(Area, Area)>,
        now: bool,
    ) -> bool {
        if evo::shows(shape).is_none() {
            return false;
        }
        for (h, head) in self.of_source(source) {
            head.alone(|| {
                for (slot, value) in head
                    .last
                    .iter()
                    .zip(pack(shape).into_iter().chain([address]))
                {
                    slot.store(value, Ordering::Relaxed);
                }
                let usual = kept(&head.usual);
                let whole = (usual[1] & 0xffff, usual[1] >> 16);
                let view = place.and_then(|(from, to)| View::placed(from, to, whole, self.widest));
                keep(&head.asked, view.map_or(usual, |v| v.words()));
                // Before the engine can be ready with it, and in this order for `picture_ends`.
                head.offset.store((address >> 8) as u32, Ordering::Relaxed);
                head.next.store(name, Ordering::Release);
                head.flips.fetch_add(1, Ordering::Relaxed);
                self.show_last(bar0, h, now);
            });
        }
        true
    }

    /// Gives the window of head `h` the last surface. A program that shows many thousand pictures per second fills the
    /// channel: then the end of the next picture tries again, so that the last one always gets to the screen.
    fn show_last(&self, bar0: &mut MappedBar0, h: usize, now: bool) {
        let head = &self.heads[h];
        let [size, layout, address] =
            [0, 1, 2].map(|i: usize| head.last[i].load(Ordering::Relaxed));
        let shape = unpack(size, layout);
        let (true, Some(format)) = (size != 0, evo::shows(&shape)) else {
            return;
        };
        let mut desk = head.desk();
        let full = !desk.show(now, |job| {
            self.give(bar0, h, job, Some((&shape, format, address)))
        });
        head.keep_desk(&desk);
        if full {
            head.late.fetch_add(1, Ordering::Relaxed);
        }
        if head.waiting.swap(full, Ordering::Relaxed) != full {
            head.listen(bar0, h);
        }
    }

    /// Keeps the last surface that Windows wanted to show for [`Screens::log`]. Any IRQL.
    pub fn note(&self, source: u32, segment: u32, address: u64, shape: Option<&Shape>) {
        let [size, layout] = shape.map_or([0; 2], pack);
        let of = [
            u64::from(source) << 32 | u64::from(segment),
            address,
            layout,
            size,
        ];
        for (slot, value) in self.seen.iter().zip(of) {
            slot.store(value, Ordering::Relaxed);
        }
    }

    /// Flip `name` of `source` has no surface to show: Windows must not wait for it. Any IRQL.
    pub fn skip(&self, source: u32, name: u64) {
        for (_, head) in self.of_source(source) {
            head.next.store(name, Ordering::Relaxed);
            head.shown.store(name, Ordering::Relaxed);
        }
    }

    /// The heads of `source` send black. The next flip ends it. Any IRQL.
    pub fn blank(&self, bar0: &mut MappedBar0, source: u32) {
        for (h, head) in self.of_source(source) {
            head.alone(|| {
                head.waiting.store(false, Ordering::Relaxed);
                self.show_nothing(bar0, h);
            });
        }
    }

    /// The window of head `h` shows nothing, from the next picture on.
    fn show_nothing(&self, bar0: &mut MappedBar0, h: usize) {
        let head = &self.heads[h];
        let mut desk = head.desk();
        desk.black(|job| self.give(bar0, h, job, None));
        head.keep_desk(&desk);
    }

    /// Does this for head `h`. `surface`: what it is, its format and its address.
    fn give(
        &self,
        bar0: &mut MappedBar0,
        h: usize,
        job: Job,
        surface: Option<(&Shape, u32, u64)>,
    ) -> bool {
        let mut m = Methods::new();
        let channel = match (job, surface) {
            (Job::Place(place), _) => {
                evo::place(&mut m, h, place);
                evo::core_update_with(&mut m, h);
                0
            }
            (Job::Surface(when), Some((shape, format, address))) => {
                evo::flip(&mut m, shape, format, address, self.tables(), when);
                1 + h
            }
            (Job::Black(tied), _) => {
                evo::blank(&mut m, tied);
                1 + h
            }
            (Job::Surface(_), None) => return false,
        };
        self.push(bar0, channel, &m)
    }

    /// Shows the last surface again after [`Screens::blank`]. Any IRQL.
    pub fn show_again(&self, bar0: &mut MappedBar0, source: u32) {
        for (h, head) in self.of_source(source) {
            head.alone(|| self.show_last(bar0, h, false));
        }
    }

    fn of_source(&self, source: u32) -> impl Iterator<Item = (usize, &Head)> {
        self.heads.iter().enumerate().filter(move |(_, head)| {
            head.open.load(Ordering::Acquire) && head.source.load(Ordering::Relaxed) == source
        })
    }

    /// Switches the reports of new pictures on or off, for the heads of one source or for all of them. Any IRQL.
    pub fn notify(&self, bar0: &mut MappedBar0, source: Option<u32>, on: bool) {
        for (h, head) in self.heads.iter().enumerate() {
            let open = head.open.load(Ordering::Acquire);
            if source.is_some_and(|s| !open || s != head.source.load(Ordering::Relaxed)) {
                continue;
            }
            head.notify.store(on, Ordering::Release);
            if open {
                bar0.write32(evo::timing_event(h), evo::LAST_DATA);
                head.listen(bar0, h);
            }
        }
    }

    /// The interrupt of the display engine, at DIRQL: `tell` gets the target and the address of the surface it shows, for each
    /// head that has ended a picture.
    pub fn picture_ends(&self, bar0: &mut MappedBar0, mut tell: impl FnMut(u32, u64)) {
        for (h, head) in self.heads.iter().enumerate() {
            if bar0.read32(evo::timing_pending(h)) & evo::LAST_DATA == 0 {
                continue;
            }
            bar0.write32(evo::timing_event(h), evo::LAST_DATA);
            head.pictures.fetch_add(1, Ordering::Relaxed);
            let next = head.next.load(Ordering::Acquire);
            let offset = head.offset.load(Ordering::Relaxed);
            let armed = bar0.read32(evo::window_armed(evo::window_of(h), 0x260));
            if armed == offset {
                head.shown.store(next, Ordering::Relaxed);
            }
            // This is an interrupt: it cannot wait for the one that is changing the window, who does this anyway.
            if head.waiting.load(Ordering::Relaxed) && !head.busy.swap(true, Ordering::Acquire) {
                self.show_last(bar0, h, false);
                head.busy.store(false, Ordering::Release);
            }
            if head.notify.load(Ordering::Acquire) {
                tell(
                    head.target.load(Ordering::Relaxed),
                    head.shown.load(Ordering::Relaxed),
                );
            }
        }
    }

    /// The line that goes to `target` now, and whether it is in the vertical blank.
    pub fn line(&self, bar0: &MappedBar0, target: u32) -> Option<(u32, bool)> {
        let of_target =
            |head: &&Head| head.now.is_some() && head.target.load(Ordering::Relaxed) == target;
        let h = self.heads.iter().position(|head| of_target(&head))?;
        let mode = self.heads[h].now?.mode;
        let line = bar0.read32(evo::raster_line(h)) & 0xffff;
        let top = u32::from(mode.v.sync) + u32::from(mode.v.back);
        let seen = line.wrapping_sub(top);
        Some((
            seen.min(u32::from(mode.v.active)),
            seen >= u32::from(mode.v.active),
        ))
    }

    /// `ScrHead`: head << 32 | mode, pictures << 32 | flips, flips that had to wait << 32 | line, address on the screen.
    pub fn log(&self, bar0: &MappedBar0) {
        let [a, b, c, d] = [0, 1, 2, 3].map(|i: usize| self.seen[i].load(Ordering::Relaxed));
        // `ScrFlip`: source << 32 | segment, address, format, tiled, block and pitch, size.
        klog::record(b"ScrFlip", a, b, c, d);
        let [plain, planes] =
            [0, 1].map(|i: usize| u64::from(self.by_kind[i].load(Ordering::Relaxed)));
        let [at_once, flags] =
            [&self.at_once, &self.flags].map(|n| u64::from(n.load(Ordering::Relaxed)));
        // `ScrKind`: plain flips << 32 | flips by planes, how many at once, the last one that was not possible, flags.
        let refused = self.refused.load(Ordering::Relaxed);
        klog::record(b"ScrKind", plain << 32 | planes, at_once, refused, flags);
        for (h, head) in self.heads.iter().enumerate() {
            let Some(want) = head.now else {
                continue;
            };
            let get = |a: &AtomicU32| u64::from(a.load(Ordering::Relaxed));
            klog::record(
                b"ScrHead",
                (h as u64) << 32
                    | u64::from(want.mode.h.active) << 16
                    | u64::from(want.mode.v.active),
                get(&head.pictures) << 32 | get(&head.flips),
                get(&head.late) << 32 | u64::from(bar0.read32(evo::raster_line(h)) & 0xffff),
                head.shown.load(Ordering::Relaxed),
            );
        }
    }
}

/// A shape in two words: its size, then format, tiled, height of a block and pitch.
fn pack(s: &Shape) -> [u64; 2] {
    let layout = u64::from(s.format) << 48 | u64::from(s.tiled) << 40 | u64::from(s.block[0]) << 32;
    [
        u64::from(s.width) << 32 | u64::from(s.height),
        layout | u64::from(s.pitch),
    ]
}

fn unpack(size: u64, layout: u64) -> Shape {
    Shape {
        format: (layout >> 48) as u32,
        width: (size >> 32) as u32,
        height: size as u32,
        samples: 1,
        tiled: layout >> 40 & 1 != 0,
        pitch: layout as u32,
        block: [(layout >> 32) as u32 & 0xff, 0],
    }
}

fn open_channel(
    card: &mut Card<'_>,
    number: usize,
    class: u32,
    instance: u32,
    buffer: u64,
) -> bool {
    // `NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER`: memory of the PC, 4 KiB.
    let mut p = [0u8; 0x38];
    fill(&mut p, 0, &[1, 0]);
    p[8..16].copy_from_slice(&buffer.to_le_bytes());
    p[16..24].copy_from_slice(&(PAGE as u64 - 1).to_le_bytes());
    fill(&mut p, 24, &[1, class, instance, 1, 3, 0, 0, 0]);
    let pushed = card.internal(0x2080_0a58, &mut p);
    let mut p = [0u8; 0x28];
    fill(&mut p, 0, &[instance]);
    let made = card.alloc(DISPLAY, CHANNEL + number as u32, class, &mut p);
    if (pushed, made) != (0, 0) {
        klog::record(
            b"ScrChan",
            number as u64,
            u64::from(pushed),
            u64::from(made),
            0,
        );
    }
    (pushed, made) == (0, 0)
}

impl Output {
    /// A new monitor: its EDID, what its link can do, and the modes that both allow.
    fn meet(&mut self, card: &mut Card<'_>) {
        const MOST: usize = 2048;
        if let Some(mut scratch) = Scratch::new(16 + MOST) {
            let p = scratch.bytes();
            fill(p, 0, &[0, self.id, MOST as u32, 0]);
            // `NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2`
            if card.ask(0x73_0245, p) == 0 {
                let size = (word(p, 8) as usize).min(EDID_BYTES) & !127;
                // GSP-RM can answer with blocks of zeros after the ones that the EDID names.
                let named = 128 * (1 + usize::from(p[16 + 126]));
                let size = size.min(named);
                self.edid[..size].copy_from_slice(&p[16..16 + size]);
                self.edid_bytes = size;
            }
        }
        self.modes.read(&self.edid[..self.edid_bytes]);
        if self.display_port {
            let mut caps = [0u8; 16];
            card.dpcd_read(self.id, 0, &mut caps);
            if caps[14] & 0x80 != 0 {
                card.dpcd_read(self.id, 0x2200, &mut caps); // the real ones, from DisplayPort 1.3 on
            }
            self.link = Link::from_dpcd(&caps).unwrap_or(Link { rate: 6, lanes: 1 });
            let link = self.link;
            self.modes.keep(|mode| link.for_mode(mode).is_some());
        } else {
            // Faster than 340 MHz needs scrambling. An EDID that names no limit has only modes that its monitor can take: one
            // with a mode of 325 MHz ran with it.
            let limit = match self.modes.tmds_limit {
                0 => 340_000_000,
                named => named.min(340_000_000),
            };
            self.modes.keep(|mode| mode.clock <= limit);
        }
        // `ScrMon`: id, bytes of the EDID << 32 | modes, rate and lanes of the link, limit of HDMI.
        klog::record(
            b"ScrMon",
            u64::from(self.id),
            (self.edid_bytes as u64) << 32 | self.modes.all().len() as u64,
            u64::from(self.link.rate) << 8 | u64::from(self.link.lanes),
            u64::from(self.modes.tmds_limit),
        );
    }

    /// Makes the way to the monitor ready for `mode` from head `h`.
    #[inline(never)]
    fn prepare(&mut self, card: &mut Card<'_>, h: usize, mode: &Timing) -> bool {
        // `NV0073_CTRL_CMD_DFP_ASSIGN_SOR`, then which one it is.
        let mut p = [0u8; 0x50];
        fill(&mut p, 0, &[0, self.id]);
        let assigned = card.ask(0x73_1152, &mut p);
        let mut p = [0u8; 0x38];
        fill(&mut p, 0, &[0, self.id]);
        let known = card.ask(0x73_028b, &mut p);
        self.sor = (word(&p, 8), word(&p, 16));
        if (assigned, known) != (0, 0) || self.sor.0 >= 8 {
            klog::record(
                b"ScrSor",
                u64::from(self.id),
                u64::from(assigned),
                u64::from(known),
                0,
            );
            return false;
        }
        if self.display_port {
            return self.train(card, h, mode);
        }
        // `NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE`
        let mut p = [0u8; 12];
        fill(&mut p, 4, &[self.id]);
        p[8] = 1;
        let status = card.ask(0x73_0273, &mut p);
        klog::record(
            b"ScrHdmi",
            u64::from(self.id),
            u64::from(status),
            u64::from(mode.clock),
            0,
        );
        status == 0
    }

    /// Tells an HDMI monitor about the picture of head `h`. All others get no such packet.
    fn describe(&self, bar0: &mut MappedBar0, h: usize, mode: &Timing) {
        let at = infoframe::registers(h);
        let control = bar0.read32(at) & !1;
        bar0.write32(at, control);
        if self.display_port || !self.modes.hdmi {
            return;
        }
        let words = infoframe::avi(mode, self.modes.range);
        for (word, at) in words.into_iter().zip((at + 8..).step_by(4)) {
            bar0.write32(at, word);
        }
        bar0.write32(at, control | 1);
    }

    fn train(&mut self, card: &mut Card<'_>, h: usize, mode: &Timing) -> bool {
        let Some(link) = self.link.for_mode(mode) else {
            return false;
        };
        let Some(stream) = link.stream(mode) else {
            return false;
        };
        card.dpcd_write(self.id, 0x600, 1); // the monitor wakes up
        pause(10);
        let mut p;
        let (mut status, mut error) = (0, 0);
        for _ in 0..3 {
            p = [0u8; 28];
            // `NV0073_CTRL_CMD_DP_CTRL`: sets lanes and rate and trains, with enhanced framing.
            let data = u32::from(link.lanes) | u32::from(link.rate) << 8 | 1 << 18;
            fill(&mut p, 0, &[0, self.id, 0x83, data]);
            status = card.ask(0x73_1343, &mut p);
            error = word(&p, 16);
            if (status, error) == (0, 0) {
                break;
            }
            pause(50);
        }
        // `NV0073_CTRL_CMD_DP_CONFIG_STREAM` for a single stream.
        let mut s = [0u8; 84];
        fill(
            &mut s,
            0,
            &[0, h as u32, self.sor.0, u32::from(self.sor.1 == 9), 1],
        );
        fill(&mut s, 24, &[stream.h_blank, stream.v_blank]);
        fill(&mut s, 68, &[1, 64, stream.watermark]);
        let streams = card.ask(0x73_1362, &mut s);
        let mut lanes = [0u8; 6];
        card.dpcd_read(self.id, 0x202, &mut lanes);
        // `ScrLink`: id, status and error of the training, rate, lanes and what the monitor says of them, status of the stream.
        klog::record(
            b"ScrLink",
            u64::from(self.id),
            u64::from(status) << 32 | u64::from(error),
            u64::from(link.rate) << 40 | u64::from(link.lanes) << 32 | u64::from(word(&lanes, 0)),
            u64::from(streams),
        );
        (status, error, streams) == (0, 0, 0)
    }
}
