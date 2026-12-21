//! Pure `#![no_std]`, `#![forbid(unsafe_code)]` WDDM device, allocation, context/channel,
//! paging, command submission, preemption, interrupt, child-display, and power state machine.
//!
//! Backed in-place inside `WddmAdapterContext` (NonPagedPool) in `kernel-wddm/src/dxgk.rs`
//! with zero kernel stack allocation.

pub mod allocation;
pub mod context;
pub mod directory;
pub mod present;
pub mod publication;
pub mod queue;

use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::rc_watchdog::RcWatchdog;
use crate::gpu::sync_timeline::SyncTimeline;
use crate::gpu::MmioAccess;
use crate::mmu::{self, Aperture, Architecture, VaSpace, K4};
use allocation::access::{State as Access, Versions};
use nv_win_abi::NvStatus;

pub const MAX_WDDM_DEVICES: usize = 64;
pub const MAX_WDDM_CONTEXTS: usize = 128;
pub const MAX_WDDM_PROCESSES: usize = 64;
pub const MAX_WDDM_HW_QUEUES: usize = 64;
pub const MAX_HOST_APERTURE_MAPS: usize = 32;
pub const MAX_PENDING_FENCES: usize = 32;

/// User submissions run on unprivileged channels, including auxiliaries.
/// 621.01 0x1402b73de selects the user class and 0x1402b63cd..e1
/// inserts that class in the low two bits independently of notification
/// flags. The supplied flags describe scheduling, never authority.
pub fn user_channel_flags(scheduling: u32) -> (u32, u32) {
    const PRIVILEGED: u32 = 1 << 5;
    const NO_ERROR_NOTIFIER: u32 = 1 << 2;
    const NO_ECC_NOTIFIER: u32 = 1 << 4;
    (
        scheduling & !PRIVILEGED,
        NO_ERROR_NOTIFIER | NO_ECC_NOTIFIER,
    )
}

/// Kernel paging channel flags (`flags+0x14` bit 5 = `PRIVILEGED_CHANNEL`,
/// `internalFlags+0xfc` bits 1:0 = `2` KERNEL per REA 1033 `1402b63cd..e1`
/// and `open-gpu-kernel-modules`) required for `MEM_OP_C/D` TLB invalidation.
pub fn kernel_channel_flags(scheduling: u32) -> (u32, u32) {
    const PRIVILEGED: u32 = 1 << 5;
    const NO_ERROR_NOTIFIER: u32 = 1 << 2;
    const NO_ECC_NOTIFIER: u32 = 1 << 4;
    const PRIVILEGE_KERNEL: u32 = 2;
    (
        scheduling | PRIVILEGED,
        NO_ERROR_NOTIFIER | NO_ECC_NOTIFIER | PRIVILEGE_KERNEL,
    )
}

/// Two disjoint sets of physical copy IDs in the low availability word.
pub(crate) const COPY_ENGINES: u64 = 0x3ff0_0000_0007_fe00;

/// GR0 copy partners, one selector per runqueue on GB202.
/// 621.01 0x14196b4f0..62d, 0x14196ca50..cce5. The pointer-bearing
/// enumeration uses the same engine IDs as the flat control at 0x141943719.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GrPartners {
    pub primary: u32,
    pub secondary: u32,
}

fn engine_bits(buf: &[u8]) -> Option<u64> {
    let (count, list) = buf.split_at_checked(4)?;
    let n = u32::from_le_bytes(count.try_into().ok()?) as usize;
    let mut mask = 0u64;
    for bytes in list.get(..n.checked_mul(4)?)?.as_chunks::<4>().0 {
        let id = u32::from_le_bytes(*bytes);
        // The high availability word cannot contain an eligible copy engine.
        mask |= 1u64.checked_shl(id).unwrap_or(0);
    }
    Some(mask)
}

impl GrPartners {
    pub fn discover(
        scratch: &mut [u8],
        mut control: impl FnMut(u32, &mut [u8]) -> bool,
    ) -> Option<Self> {
        let buf = scratch.get_mut(..0x154)?;
        buf.fill(0);
        if !control(0x2080_0170, buf) {
            return None;
        }
        let copy = engine_bits(buf)? & COPY_ENGINES;
        let mut select = |queue: u32| {
            let p = &mut buf[..0x90];
            p.fill(0);
            p[..4].copy_from_slice(&1u32.to_le_bytes());
            p[4..8].copy_from_slice(&0xca6fu32.to_le_bytes());
            p[8..12].copy_from_slice(&queue.to_le_bytes());
            let candidates = if control(0x2080_0147, p) {
                copy & engine_bits(&p[12..])?
            } else {
                0
            };
            Some(if candidates.is_power_of_two() {
                candidates.trailing_zeros()
            } else if queue == 0 {
                11
            } else {
                // Only architectures below 0x1a0 inherit the primary selector.
                0
            })
        };
        Some(Self {
            primary: select(0)?,
            secondary: select(1)?,
        })
    }
}

/// Ordinary graphics branch only (621.01 0x14197fb80). The indexed
/// constructor sets descriptor bit 24 on both kinds of auxiliary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrRole {
    Graphics,
    Producer,
    Child,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GrObjects {
    pub copy: u32,
    pub inline: u32,
    pub twod: u32,
    pub threed: u32,
    pub compute: u32,
}

/// Issue the selected GB202 objects in stock order. A zero handle after
/// selection fails the group. The caller owns the parent until commit.
/// 0x141980a67..c3d, 0x141980dfb..e4c, 0x1419834bf and 0x141983602.
pub fn allocate_gr_objects(
    role: GrRole,
    partners: GrPartners,
    mut alloc: impl FnMut(u32, u32) -> Option<u32>,
) -> Option<GrObjects> {
    let mut objects = GrObjects::default();
    objects.allocate(role, partners, |class, engine, slot| {
        *slot = alloc(class, engine)?;
        Some(())
    })?;
    Some(objects)
}

impl GrObjects {
    /// Construct in stock order while preserving the accepted prefix.
    /// A lost receipt leaves the candidate in its slot and returns None.
    /// A confirmed rejection leaves its slot empty. Never reuse a partial set.
    pub fn allocate(
        &mut self,
        role: GrRole,
        partners: GrPartners,
        mut alloc: impl FnMut(u32, u32, &mut u32) -> Option<()>,
    ) -> Option<()> {
        if *self != Self::default() {
            return None;
        }
        let mut required = |cls, engine, slot: &mut u32| {
            alloc(cls, engine, slot)?;
            (*slot != 0).then_some(())
        };
        let engine = match role {
            GrRole::Graphics => partners.primary,
            GrRole::Producer => 0,
            GrRole::Child => partners.secondary,
        };
        if engine != 0 {
            required(0xcab5, engine, &mut self.copy)?;
        }
        if role == GrRole::Graphics {
            required(0xcd40, 0, &mut self.inline)?;
            required(0x902d, 0, &mut self.twod)?;
            required(0xce97, 0, &mut self.threed)?;
        }
        required(0xcec0, 0, &mut self.compute)
    }
}

/// An ordering marker needs no channel. Any real work retains its slot
/// (and thus its node's fence cap) until it can actually be submitted.
pub fn needs_channel(count: u32, inline: usize, streams: &[u32]) -> bool {
    count != 0 || inline != 0 || streams.iter().any(|&n| n != 0)
}

/// Ordinary-channel globals, in the order returned by the 621.01
/// selector. External IDs 3..10 map to global indices 0..7
/// (0x14046022c) and engine properties 0x11..0x18. The separate
/// unrestricted map (11) is never supplied for user submissions.
pub const GR_GLOBAL_IDS: [u16; 8] = [3, 4, 5, 6, 7, 8, 9, 10];
pub const GR_GLOBAL_COUNT: usize = GR_GLOBAL_IDS.len();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrBufferSpec {
    pub size: usize,
    pub alignment: usize,
}

impl GrBufferSpec {
    /// Read GR0's size and alignment from the static engine table.
    pub fn global(properties: &[u8], index: usize) -> Option<Self> {
        let id = *GR_GLOBAL_IDS.get(index)?;
        let offset = (0x11 + usize::from(id - 3)) * 8;
        let pair = properties.get(offset..offset + 8)?;
        let size = u32::from_le_bytes(pair[..4].try_into().ok()?) as usize;
        let alignment = u32::from_le_bytes(pair[4..].try_into().ok()?) as usize;
        if size != 0 && alignment != 0 && !alignment.is_power_of_two() {
            return None;
        }
        Some(Self {
            size: size.checked_add(4095)? & !4095,
            alignment: alignment.max(4096),
        })
    }

    /// The DMA owner retains the whole allocation. Only its aligned
    /// subrange is initialized by firmware and mapped into each VAS.
    pub fn allocation_size(self) -> Option<usize> {
        if self.size == 0 || self.alignment < 4096 || !self.alignment.is_power_of_two() {
            return None;
        }
        self.size.checked_add(self.alignment - 4096)
    }

    pub fn aligned_base(self, base: u64, length: usize) -> Option<u64> {
        let mask = self.alignment.checked_sub(1)? as u64;
        let start = base.checked_add(mask)? & !mask;
        let end = start.checked_add(self.size as u64)?;
        (self.size != 0
            && base != 0
            && self.alignment.is_power_of_two()
            && end <= base.checked_add(length as u64)?)
        .then_some(start)
    }
}

/// GB202 registered primary queue, fresh uncompressed class 3Eh allocation.
/// This is a type-zero physical request, with the query override clear.
/// 621.01 0x1405522c1 clears the kind before 0x1403d8d40 decides whether
/// to preserve it or select a new kind. This policy belongs to the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PagingQueueKind {
    Pitch = 0,
    Generic = 6,
}

impl PagingQueueKind {
    /// G.A89 allows reuse. The joint predicate at 0x1401aa340 forces
    /// selection even when reuse is available.
    pub const fn from_policy(allow_reuse: bool, force_selection: bool) -> Self {
        if allow_reuse && !force_selection {
            Self::Pitch
        } else {
            Self::Generic
        }
    }

    /// 0x14066277c selects aperture 3 for this system allocation.
    /// 0x140664350 uses PCF 0x11 and inserts the descriptor's kind.
    pub fn page_entry(self, physical: u64) -> Option<u64> {
        system_page_entry(physical, Aperture::SystemNonCoherent, self as u8, false)
    }
}

/// The GR context range is reserved to the engine. Private queue and
/// semaphore pages use the ordinary user mapping. 621.01 0x140773957 requests
/// protected contiguous FECS storage. In Ver3 PCF the privilege bit is
/// bit 1 of bits 7:3 (uncached RW atomic ACD 0x11 -> 0x13).
pub fn gr_page_entry(physical: u64, context: bool) -> Option<u64> {
    let entry = system_page_entry(physical, Aperture::SystemCoherent, 6, context)?;
    Some(entry | (u64::from(context) << 4))
}

pub fn gr_vram_page_entry(physical: u64) -> Option<u64> {
    let entry = system_page_entry(physical, Aperture::Video, 6, true)?;
    Some(entry | (1 << 4))
}

fn system_page_entry(physical: u64, aperture: Aperture, kind: u8, cached: bool) -> Option<u64> {
    mmu::encode_pte_v3_with_kind(
        mmu::Pte {
            address: physical,
            aperture,
            protection: mmu::Protection::ReadWriteAtomic,
            cached,
            access_counters_disabled: true,
        },
        kind,
    )
    .ok()
}

/// 621.01 0x1405b38f0 selects the ordered candidates. 0x1405b3ad0
/// compacts PA initialization and VA binding into one slot per resource.
/// The backing storage belongs to the caller (the kernel's RPC buffer).
pub struct GrPromotion<'a> {
    bytes: &'a mut [u8],
    count: usize,
    previous: Option<u16>,
}

impl<'a> GrPromotion<'a> {
    pub const SIZE: usize = 0x230;
    pub const COMPUTE: [u16; 6] = [0, 1, 2, 9, 10, 11];
    pub const GRAPHICS: [u16; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

    pub fn new(out: &'a mut [u8], instance: u32, client: u32, channel: u32) -> Option<Self> {
        if client == 0 || channel == 0 {
            return None;
        }
        let engine = instance.checked_add(1)?;
        let bytes = out.get_mut(..Self::SIZE)?;
        bytes.fill(0);
        bytes[..4].copy_from_slice(&engine.to_le_bytes());
        bytes[12..16].copy_from_slice(&client.to_le_bytes());
        bytes[16..20].copy_from_slice(&channel.to_le_bytes());
        Some(Self {
            bytes,
            count: 0,
            previous: None,
        })
    }

    /// An absent resource consumes no entry. For this driver's coherent
    /// system pages the physical attribute is 5 (0x140460118).
    pub fn add(&mut self, id: u16, init: Option<(u64, u64)>, mapping: Option<u64>) -> Option<()> {
        if init.is_none() && mapping.is_none() {
            return Some(());
        }
        if self.previous.is_some_and(|last| id <= last)
            || !Self::GRAPHICS.contains(&id)
            || matches!(init, Some((0, _) | (_, 0)))
            || mapping == Some(0)
        {
            return None;
        }
        let start = 0x30 + self.count * 0x20;
        let entry = self.bytes.get_mut(start..start + 0x20)?;
        if let Some((pa, size)) = init {
            entry[..8].copy_from_slice(&pa.to_le_bytes());
            entry[16..24].copy_from_slice(&size.to_le_bytes());
            entry[24..28].copy_from_slice(&5u32.to_le_bytes());
            entry[30] = 1;
            entry[31] = u8::from(mapping.is_none());
        }
        if let Some(va) = mapping {
            entry[8..16].copy_from_slice(&va.to_le_bytes());
        }
        entry[28..30].copy_from_slice(&id.to_le_bytes());
        self.count += 1;
        self.bytes[40..44].copy_from_slice(&(self.count as u32).to_le_bytes());
        self.previous = Some(id);
        Some(())
    }

    /// 621.01 PA dispatch 0x1404601c4. The GFXP control block, FECS
    /// events and ordinary register map have independent initialization
    /// bits. The caller commits the returned mask only on RPC success.
    pub fn initialize_globals(
        &mut self,
        initialized: u16,
        mut backing: impl FnMut(usize) -> Option<(u64, u64)>,
    ) -> Option<u16> {
        let mut next = initialized;
        for (i, id) in GR_GLOBAL_IDS.into_iter().enumerate() {
            if matches!(id, 8..=10) && initialized & (1 << i) == 0 {
                if let Some(range) = backing(i) {
                    self.add(id, Some(range), None)?;
                    next |= 1 << i;
                }
            }
        }
        Some(next)
    }

    /// GSP 0x136a504..530 registers each VA against the channel's
    /// address space. FECS later consumes index 6 at 0x19f844c.
    pub fn bind_globals(
        &mut self,
        initialized: u16,
        mappings: &[u64; GR_GLOBAL_COUNT],
    ) -> Option<()> {
        for (i, id) in GR_GLOBAL_IDS.into_iter().enumerate() {
            let va = mappings[i];
            if va != 0 {
                if matches!(id, 8..=10) && initialized & (1 << i) == 0 {
                    return None;
                }
                self.add(id, None, Some(va))?;
            }
        }
        Some(())
    }

    pub fn finish(self) -> Option<&'a mut [u8]> {
        (self.count != 0).then_some(self.bytes)
    }
}

/// Standard surface fields used in the NVKM private allocation descriptor.
#[derive(Debug, PartialEq, Eq)]
pub struct StandardSurface {
    pub pitch: u32,
    pub rows: u32,
    pub segments: u32,
    pub attributes: u64,
    pub usage: u32,
}

/// 621.01 shared primary (0x1418c9ace), shadow (0x1418c994d)
/// and staging (0x1418c984d). All supported OS builds are above
/// the shared-primary access threshold at 0x1418c9d39.
pub fn standard_surface(kind: u32, width: u32, height: u32, bits: u32) -> Option<StandardSurface> {
    if width == 0 || height == 0 || bits < 8 {
        return None;
    }
    let pitch = width.checked_mul(bits >> 3)?.checked_add(127)? & !127;
    let (rows, segments, attributes, usage) = match kind {
        1 => (height, 1, 0x80a, 0x804),
        2 => (height.checked_add(7)? & !7, 0x40, 0, 0x1200),
        3 => (height, 0x40, 0, 0x2200),
        _ => return None,
    };
    Some(StandardSurface {
        pitch,
        rows,
        segments,
        attributes,
        usage,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct AllocationPolicy {
    pub placement: crate::segments::Placement,
    selectors: crate::segments::Selectors,
    pub flags: u32,
    pub alignment: u32,
}

// Initial segment and access projection for the current two providers.
// This path does not claim a result for unknown C19/C78, RM alignment,
// or the later advanced placement and residency flags.
fn allocation_policy(
    attributes: u64,
    usage: u32,
    selectors: crate::segments::Selectors,
    prebuilt: bool,
    versions: Option<Versions>,
) -> Result<AllocationPolicy, nv_win_abi::NtStatus> {
    let mut state = Access {
        attributes,
        selectors,
        usage,
        secondary: 0,
        internal: (attributes as u32 >> 8) & 0x10000,
        extension: 0,
    };
    state.selectors.fold();
    state.after_admission(attributes & 0x400 != 0, versions)?;
    state.restrict_host(None, prebuilt)?;
    let sel = state.selectors;
    let host_aligned = sel.read & 1 == 0 || sel.read & 0x40 != 0;
    Ok(AllocationPolicy {
        placement: sel.resolve(attributes & (1 << 12) != 0),
        selectors: sel,
        flags: state.host_flags(),
        alignment: if attributes & 0x800 != 0 && host_aligned {
            0x10000
        } else {
            0x1000
        },
    })
}

/// Ordinary single-adapter allocation state at the placement boundary.
/// Keep the private caller buffer alive separately from DXGK_ALLOCATIONINFO,
/// whose input pointer and length are cleared on successful publication.
pub struct AllocationInput {
    pub policy: AllocationPolicy,
    // A+60 is the surface extent. A+68 includes page rounding.
    extent: u64,
    /// Input row count at +6a, separate from the D3D surface height.
    pub rows: u32,
    pub flags: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub priority: u32,
}

impl AllocationInput {
    pub const PRIVATE_BYTES: usize = 0x24a;

    /// B+60. This need not match the allocated or aligned size at B+68.
    pub fn extent(&self) -> u64 {
        self.extent
    }

    // 1418d6130, 1418ca0ac..11f, 1418ca2ba, 1418ca528..595.
    // Validated dwords are unaligned. The size at +ce is a later
    // serialization result, never an input to the constructor maximum.
    pub fn decode(p: &mut [u8]) -> Result<Self, nv_win_abi::NtStatus> {
        Self::decode_inner(p, None)
    }

    /// The Windows entry point supplies the actual OS and negotiated
    /// provider version before resolving placement or allocating storage.
    pub fn decode_for(p: &mut [u8], versions: Versions) -> Result<Self, nv_win_abi::NtStatus> {
        Self::decode_inner(p, Some(versions))
    }

    fn decode_inner(
        p: &mut [u8],
        versions: Option<Versions>,
    ) -> Result<Self, nv_win_abi::NtStatus> {
        use nv_win_abi::NtStatus;
        let selectors = crate::segments::Selectors::decode(p).ok_or(NtStatus::INVALID_PARAMETER)?;
        let word = |i: usize| u32::from_le_bytes(p[i..i + 4].try_into().unwrap());
        let attrs = u64::from_le_bytes(p[0x10..0x18].try_into().unwrap());
        let usage = word(0x20);
        let wide = attrs & (1 << 50) != 0;
        let x = word(0x112);
        let y = u64::from_le_bytes(p[0x116..0x11e].try_into().unwrap());
        let standard_type = word(0x1e6);
        let layout = word(0x11e) & 0x20000 != 0;
        if (attrs & (1 << 46) != 0 && attrs & 6 == 0)
            || (y != 0 && (!wide || x != 0))
            || (wide && y > u64::from(u32::MAX) && standard_type != 5)
            || (standard_type == 5 && attrs & (1 << 56) == 0)
        {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        let selected = if wide { y } else { u64::from(x) };
        let pitch = if layout {
            crate::surface::physical_pitch(word(0x126), word(0x132))
        } else {
            word(0x10e)
        };
        let rows = word(0x6a);
        let width = word(0x30);
        let height = word(0x34);
        let format = word(0x28);
        let priority = match word(0x8a) {
            0 => 0x7810_0000,
            n => n,
        };
        let prebuilt = word(0xee) != 0;
        if attrs & 0x180 == 0x180 && attrs & (1 << 30) == 0 {
            if layout {
                p[0x146..0x14e].copy_from_slice(&selected.to_le_bytes());
            } else if pitch == 0 {
                return Err(NtStatus::INVALID_PARAMETER);
            }
        }
        if (attrs & (1 << 51) != 0 && !layout) || (attrs & (1 << 39) != 0 && attrs & (1 << 24) == 0)
        {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        let raw = if layout {
            selected
        } else {
            selected.max(u64::from(pitch.wrapping_mul(rows)))
        };
        // Ordinary placement uses 4 KiB granularity. Indexed, tiled and
        // promoted page modes have additional provider layout transforms.
        let size = raw.checked_add(0xfff).ok_or(NtStatus::INVALID_PARAMETER)? & !0xfff;
        if size == 0 {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        Ok(Self {
            policy: allocation_policy(attrs, usage, selectors, prebuilt, versions)?,
            extent: raw,
            rows,
            flags: attrs,
            size,
            width,
            height,
            pitch,
            format,
            priority,
        })
    }

    /// 1418d0a15..a29 and 1418d5c48..ca3. Full P, not payload P+10.
    pub fn write_back(&self, p: &mut [u8; Self::PRIVATE_BYTES]) {
        // V+A8 and V+D8 at 1418d5a52..a99. The wide destination
        // zero-extends the same 32-bit getter. Preserve the other field.
        p[0x10e..0x112].copy_from_slice(&self.pitch.to_le_bytes());
        let extent = self.extent as u32;
        if p[0x16] & 4 != 0 {
            p[0x116..0x11e].copy_from_slice(&u64::from(extent).to_le_bytes());
        } else {
            p[0x112..0x116].copy_from_slice(&extent.to_le_bytes());
        }
        // 1418d5acb publishes the normalized private selectors, not
        // the subsequent segment masks in DXGK_ALLOCATIONINFO.
        let sel = self.policy.selectors;
        p[0x72..0x76].copy_from_slice(&u32::from(sel.read).to_le_bytes());
        p[0x76..0x7a].copy_from_slice(&u32::from(sel.write).to_le_bytes());
        p[0x7a..0x7e].copy_from_slice(&u32::from(sel.preferred).to_le_bytes());
        p[0xca..0xce].copy_from_slice(&self.pitch.to_le_bytes());
        p[0xce..0xd6].copy_from_slice(&self.size.to_le_bytes());
        p[0xd6..0xde].copy_from_slice(&self.size.wrapping_sub(1).to_le_bytes());
        p[0x8a..0x8e].copy_from_slice(&self.priority.to_le_bytes());
    }
}

/// The private context and its submission flags are independent. 621.01:
/// 0x141903568, 0x140e10a10 (table +0xe10a6c), 0x141903a62,
/// 0x141903af2, 0x14198316a and 0x1419832b1.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GpContext {
    pub mode: u8,
    pub index: u8,
    pub name: u32,
    pub parent: u32,
}

impl GpContext {
    pub fn decode(data: &[u8]) -> Option<Self> {
        let word = |i: usize| Some(u32::from_le_bytes(data.get(i..i + 4)?.try_into().ok()?));
        context::Factory::Ordinary.classify(0, Some(data))?;
        let flags = word(0x14)?;
        Some(Self {
            mode: ((flags >> 5) & 7) as u8,
            index: ((flags >> 8) & 15) as u8,
            name: word(0x20)?,
            parent: word(0xd54)?,
        })
    }
    pub const fn indexed(self) -> bool {
        matches!(self.mode, 1 | 2)
    }
}

/// The per-lane submission serial and the OS completion fence are
/// independent DWORDs. See 0x140e3a18e..0x140e3a1ed, 0x140e3a3a8..af.
/// One lane per set affinity bit (0x141904659..67e).
pub const GP_LANES: usize = 8 * SCHEDULER_NODES as usize;
pub fn gp_lane(node: u32, adapter: u32) -> Option<usize> {
    if node >= SCHEDULER_NODES || adapter >= 8 {
        return None;
    }
    Some((8 * node + adapter) as usize)
}
pub fn reserve_gp_sequence(sequences: &mut [u32; GP_LANES], lane: usize) -> Option<u32> {
    let seq = sequences.get_mut(lane)?;
    *seq = seq.wrapping_add(1);
    Some(*seq)
}

/// RM client and channel object, 0x140e3b37d..3a0 and 0x14009f125.
/// A doorbell token is used only to ring that object's queue.
pub const fn gp_identity(client: u32, channel: u32) -> u64 {
    if client == 0 || channel == 0 {
        0
    } else {
        ((client as u64) << 32) | channel as u64
    }
}

// 0x141981e0f, 0x140e30628..650 reserve four 32-byte records at the
// original PB GPU base before advancing both command cursors.
pub const GP_HEADER_BYTES: usize = 4 * 32;
/// The 32-byte header entries are followed by KMD-owned commands.
/// This port uses fixed-size records to hold the progress release,
/// completion and transition method until its completion is observed.
/// The last 256 bytes of the smallest PB belong to SET_OBJECT.
pub const GP_RECORDS: usize = (0xff00 - GP_HEADER_BYTES) / 96;
pub const fn gp_completion_offset(id: u32) -> usize {
    GP_HEADER_BYTES + (id as usize % GP_RECORDS) * 96
}
pub const fn gp_sync_offset(id: u32) -> usize {
    gp_completion_offset(id) + 64
}

/// 621.01 0x140e30097..0x140e30120, 0x140e303bf. Reserve an
/// entire range only if a slot will remain empty after publication.
pub fn gp_fits(cap: u32, put: u32, get: u32, required: u32) -> bool {
    let get = if get == u32::MAX { put } else { get };
    crate::scheduler::ring::credits(cap, put, get).is_some_and(|free| required < free)
}
pub const fn gp_slot_retired(assigned: u32, completed: u32) -> bool {
    assigned == 0 || completed.wrapping_sub(assigned) < 0x8000_0000
}

/// 0x140e59525..0x140e59556 and 0x140e38b91..0x140e38bc0.
/// The released value is the cursor before appending this method.
pub fn gp_progress(base: u64, put: u32) -> [u32; 6] {
    let dst = base + 0x40;
    [0x2005_0017, dst as u32, (dst >> 32) as u32, put, 0, 1]
}

/// The 621.01 indexed descriptor has 32 consecutive 64-bit slots
/// between wire offsets 0x170 and 0x270. The next word is a last index.
pub const GP_PREFIX_CAPACITY: usize = (0x270 - 0x170) / 8;

/// Decode one fresh prefix. The caller owns the queue entry through
/// consumption, so it must never append this prefix again on a partial retry.
/// In 621.01 the translation at 0x140e3cb77 copies the indexed block
/// independently of the bit-1 scalar copy at 0x140e3d31c. The producer
/// at 0x140e59190 is a do-while loop, even when the last index is zero.
/// The adjacent 0x274 field is a channel count, not a last index.
///
/// Return None for a malformed range before writing any output.
pub fn decode_gp_prefix(
    wire: &[u8],
    indexed: bool,
    out: &mut [u64; GP_PREFIX_CAPACITY],
) -> Option<usize> {
    let word = |i: usize| Some(u32::from_le_bytes(wire.get(i..i + 4)?.try_into().ok()?));
    let Some(first) = wire.get(0x170..0x178) else {
        return Some(0);
    };
    let scalar = word(0x28)? & 2 != 0;
    let last = word(0x270).unwrap_or(0) as usize;
    let channels = word(0x274).unwrap_or(0) as usize;
    let n = if indexed {
        if channels > 16 || last >= GP_PREFIX_CAPACITY || wire.len() < 0x27c + 8 * channels {
            return None;
        }
        last + 1
    } else if scalar {
        1
    } else {
        return Some(0);
    };
    if first == [0; 8] && last == 0 {
        return Some(0);
    }
    let bytes = wire.get(0x170..0x170 + n * 8)?;
    let entries = bytes.as_chunks::<8>().0;
    if entries.contains(&[0; 8]) {
        return None;
    }
    for (dst, src) in out.iter_mut().zip(entries) {
        *dst = u64::from_le_bytes(*src);
    }
    Some(n)
}

/// Current single-owner mapping. The base channel also owns descriptor
/// zero. Each nonzero descriptor gets its own ordinary TSG channel.
/// The extra producer is outside that namespace (621.01 0x141983457,
/// 0x141983625, 0x1419836f8, 0x141983735 and 0x1400be0d0).
pub const GP_CHANNELS: usize = 16;
/// Standalone contexts have a distinct list of up to 31 auxiliaries
/// (0x141983a85..0x141983c20). Reserve a separate producer slot.
pub const GP_PRODUCER: usize = 31;
pub fn ordinary_members(data: &[u8]) -> u32 {
    let mut members = 0;
    for i in 0..31 {
        let off = 0x30 + 8 * i;
        let Some(dw) = data.get(off..off + 4) else {
            break;
        };
        if dw == [0; 4] {
            break;
        }
        members |= 2 << i;
    }
    members
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpRoute {
    Main,
    Auxiliary(usize),
}

pub const fn descriptor_route(index: usize) -> Option<GpRoute> {
    match index {
        0 => Some(GpRoute::Main),
        1..GP_CHANNELS => Some(GpRoute::Auxiliary(index - 1)),
        _ => None,
    }
}

/// One contiguous, page-bounded piece of a reserved GPFIFO range.
/// The destination offset excludes any leading acquire or inline setup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpPage {
    pub route: GpRoute,
    pub va: u64,
    pub dst: u32,
    pub count: u32,
}

/// 621.01 0x140e59220, 0x140e594d9..e0 and 0x140e5967f:
/// skip empty descriptors, stop on transfer failure. Only the caller
/// receiving Ok may release a PUT. No guest pointer is retained.
#[inline(never)]
pub fn stage_gp_pages(
    base: u64,
    main: u32,
    counts: &[u32],
    offsets: &[u32; GP_CHANNELS],
    mut copy: impl FnMut(GpPage) -> Result<(), u32>,
) -> Result<(), (GpPage, u32)> {
    for slot in 0..=counts.len() {
        let (route, offset, count, mut dst) = if slot == counts.len() {
            (GpRoute::Main, 0, main, counts.first().copied().unwrap_or(0))
        } else {
            let Some(route) = descriptor_route(slot) else {
                return Err((
                    GpPage {
                        route: GpRoute::Main,
                        va: base,
                        dst: 0,
                        count: main,
                    },
                    1,
                ));
            };
            (route, offsets[slot], counts[slot], 0)
        };
        if count == 0 {
            continue;
        }
        let mut va = base.saturating_add(u64::from(offset));
        let mut left = count;
        if base == 0
            || va & 7 != 0
            || va.saturating_add(u64::from(count) * 8) > 1 << 47
            || dst.checked_add(count).is_none()
        {
            return Err((
                GpPage {
                    route,
                    va,
                    dst,
                    count,
                },
                1,
            ));
        }
        while left != 0 {
            let n = left.min((4096 - (va as u32 & 4095)) / 8);
            let page = GpPage {
                route,
                va,
                dst,
                count: n,
            };
            copy(page).map_err(|why| (page, why))?;
            va += u64::from(n) * 8;
            left -= n;
            dst += n;
        }
    }
    Ok(())
}

/// The queue owns a fresh packet. Only an indexed prefix belongs to
/// the separate producer. Scalar setup and inline work remain on main.
pub fn split_gp_prefix(entries: &[u64], indexed: bool) -> (&[u64], &[u64]) {
    if !indexed {
        (&[], entries)
    } else {
        (entries, &[])
    }
}

/// The transition tests the producer's identity, independently of its
/// progress. Stock 0x140e58efa-0x140e58f37, 0x140e59378, 0x140e597a0.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpSync {
    pub address: u64,
    pub value: u32,
    pub acquire: bool,
}

impl GpSync {
    pub fn producer(base: u64, value: u32, previous: u64, current: u64) -> Option<Self> {
        if base == 0 || current == 0 {
            return None;
        }
        Some(Self {
            address: base.checked_add(0x20)?,
            value,
            acquire: previous != current,
        })
    }
    /// Blackwell host methods selected by 621.01 0x140010ee8,
    /// 0x140e590ef-0x140e59119 and 0x140e593be-0x140e5941b.
    /// The producer sequence is distinct from the WFI completion word.
    pub fn words(self, wait: bool) -> [u32; 6] {
        self.method(true, true, wait).0
    }

    pub(crate) fn method(self, wide: bool, cap66: bool, wait: bool) -> ([u32; 6], usize) {
        let control = match (wait, cap66) {
            (true, true) => 0x1003,
            (true, false) => 0x1004,
            (false, true) => 0x1001,
            (false, false) => 0x101002,
        };
        crate::scheduler::push::semaphore(wide, 0, self.address, self.value, control)
    }
}

/// Maximum number of decoded inline entries retained by the current frontend.
pub const INLINE_GP_CAPACITY: usize = 64;

/// The 0x354 inline list has a declared element count (621.01
/// 0x140e3cf3b..0x140e3cfc1). Consume that many source positions even
/// when a slot is empty. Never search the reusable tail for replacements.
/// The older 0x30 layout supplies a byte slice without that count.
pub fn decode_inline_gp(
    bytes: &[u8],
    count: Option<u32>,
    out: &mut [u64; INLINE_GP_CAPACITY],
) -> usize {
    let limit = count.map_or(usize::MAX, |n| n as usize);
    let mut n = 0;
    for entry in bytes.as_chunks::<8>().0.iter().take(limit) {
        let word = u64::from_le_bytes(*entry);
        if word != 0 {
            out[n] = word;
            n += 1;
            if n == out.len() {
                break;
            }
        }
    }
    n
}

/// GpuEngineTopology for the current single-adapter miniport.
pub const SCHEDULER_NODES: u32 = crate::rmapi::NODE_COUNT as u32;

/// Current single-adapter topology. DriverCaps and PhysicalAdapterCaps
/// both expose the same selected paging ordinal (141951275, 1419525da).
pub const PAGING_NODE: u32 = crate::rmapi::PAGING.ordinal;

/// The adapter owner supplies these values. Keep the VPR mirror
/// separate, since 141944e82 initializes both before querying caps.
#[derive(Clone, Copy)]
pub struct PhysicalAdapterCaps {
    pub nodes: u32,
    pub paging: u32,
    pub handle: u64,
    pub version: u32,
    pub vpr_setting: u8,
    pub vpr_node: u32,
}

impl PhysicalAdapterCaps {
    /// 14195259f..269a. Only write the defined fields for this
    /// version. Flags are read-modify-write, even when VPR is disabled.
    pub fn write(self, out: &mut [u8]) -> Option<()> {
        let move_paging = self.version >= 0x2100;
        let vpr = move_paging && self.vpr_setting == 1;
        let out = out.get_mut(..if vpr { 0x18 } else { 0x14 })?;
        out[..2].copy_from_slice(&(self.nodes as u16).to_le_bytes());
        out[2..4].copy_from_slice(&(self.paging as u16).to_le_bytes());
        out[8..16].copy_from_slice(&self.handle.to_le_bytes());
        out[0x10] = (out[0x10] & !1) | 2;
        if move_paging {
            out[0x10] |= 4;
        }
        if vpr {
            out[0x10] |= 8;
            out[0x14..0x18].copy_from_slice(&u32::from(self.vpr_node as u16).to_le_bytes());
        }
        Some(())
    }
}

/// PTIMER width currently exposed by this miniport. A zero entry tells
/// VidSch to request driver formatting instead of consuming timestamps directly.
pub const HISTORY_PRECISION_BITS: u32 = 64;

/// The output is one word per advertised node. Stock 621.01 checks
/// the entire array before writing any entry (0x14195425e..0x14195431f).
pub fn history_precision(out: &mut [u32]) -> Option<()> {
    out.get_mut(..SCHEDULER_NODES as usize)?
        .fill(HISTORY_PRECISION_BITS);
    Some(())
}

/// Format the 64-bit history records used by this miniport. Offsets are
/// source bytes relative to the timestamp area. A zero continuation is final.
/// The 621.01 worker at 0x140e469d9..0x140e46b4a supports packed records
/// and the second qword of each timestamp pair. Validate before copying.
pub fn format_history(source: &[u8], dest: &mut [u8], offset: u32) -> Option<(u32, u32)> {
    const TIME: usize = (HISTORY_PRECISION_BITS / 8) as usize;
    let header = source.get(..16)?;
    let total = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    let private = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
    let payload = source.get(16..)?;
    let mut data = payload.get(private..)?;
    let paired = if private == 8 {
        let skip = u32::from_le_bytes(payload[..4].try_into().ok()?).min(16) as usize;
        data = data.get(skip..)?;
        payload[4] & 1 != 0
    } else {
        false
    };
    let stride = if paired { 2 * TIME } else { TIME };
    let start = offset as usize;
    if !start.is_multiple_of(stride) || dest.len() < TIME {
        return None;
    }
    let end = total.checked_mul(stride)?;
    let records = data.get(start..end)?;
    let n = (records.len() / stride).min(dest.len() / TIME);
    let consumed = start.checked_add(n.checked_mul(stride)?)?;
    let next = if consumed == end {
        0
    } else {
        u32::try_from(consumed).ok()?
    };
    let dst = &mut dest[..n * TIME];
    if paired {
        for (out, pair) in dst
            .as_chunks_mut::<TIME>()
            .0
            .iter_mut()
            .zip(records.as_chunks::<{ 2 * TIME }>().0.iter())
        {
            out.copy_from_slice(&pair[TIME..]);
        }
    } else {
        dst.copy_from_slice(&records[..n * TIME]);
    }
    Some((n as u32, next))
}

/// EngineOrdinal selects the physical adapter within a node.
pub fn scheduler_node(node: u32, engine: u32) -> Option<usize> {
    (node < SCHEDULER_NODES && engine == 0).then_some(node as usize)
}

/// This miniport advertises DMA-buffer boundary preemption. A preemption
/// request has its own ID and can never retire a submitted DMA buffer.
pub fn preempt_ready(submitted: u32, completed: u32, queued: bool) -> bool {
    !queued && submitted == completed
}

/// DXGK_BUILDPAGINGBUFFER_OPERATION, WDK 10.0.28000.0.
/// 621.01 dispatcher 0x14194ac50, table RVA 0x194afd4. This
/// miniport registers WDDM 2.6, below the op 17 interface gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum PagingOperation {
    Discard = 2,
    MapAperture = 5,
    UnmapAperture = 6,
    TransferVirtual = 8,
    FillVirtual = 9,
    InitContextResource = 10,
    UpdatePageTable = 11,
    FlushTlb = 12,
    UpdateContextAllocation = 13,
    NotifyResidency = 15,
    SignalMonitoredFence = 16,
}

impl TryFrom<u32> for PagingOperation {
    type Error = NvStatus;

    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        match raw {
            2 => Ok(Self::Discard),
            5 => Ok(Self::MapAperture),
            6 => Ok(Self::UnmapAperture),
            8 => Ok(Self::TransferVirtual),
            9 => Ok(Self::FillVirtual),
            10 => Ok(Self::InitContextResource),
            11 => Ok(Self::UpdatePageTable),
            12 => Ok(Self::FlushTlb),
            13 => Ok(Self::UpdateContextAllocation),
            // 0x14194af3c. No CPU mapping is supplied for the two
            // D3DGPU_VIRTUAL_ADDRESS values in a COPY_RANGE.
            14 => Err(NvStatus::NOT_SUPPORTED),
            15 => Ok(Self::NotifyResidency),
            16 => Ok(Self::SignalMonitoredFence),
            _ => Err(NvStatus::INVALID_ARGUMENT),
        }
    }
}

pub const PAGING_OP_TRANSFER: u32 = 0;
pub const PAGING_OP_FILL: u32 = 1;
pub const PAGING_OP_UPDATE_PAGE_TABLE: u32 = PagingOperation::UpdatePageTable as u32;
pub const PAGING_OP_TRANSFER_VIRTUAL: u32 = PagingOperation::TransferVirtual as u32;
pub const PAGING_OP_FILL_VIRTUAL: u32 = PagingOperation::FillVirtual as u32;

/// Pending fence completion event waiting to be delivered via `DxgkCbNotifyInterrupt` / `Dpc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingFenceInterrupt {
    pub valid: bool,
    pub node_ordinal: u32,
    pub fence_id: u32,
    pub monitored_value: u64,
    pub is_hw_queue: bool,
}

impl PendingFenceInterrupt {
    const fn empty() -> Self {
        Self {
            valid: false,
            node_ordinal: 0,
            fence_id: 0,
            monitored_value: 0,
            is_hw_queue: false,
        }
    }
}

/// WDDM 2.4 Hardware Queue entry (`DxgkDdiCreateHwQueue` / `SubmitCommandToHwQueue`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WddmHwQueueEntry {
    pub configuration: queue::Configuration,
    pub in_use: bool,
    pub handle: u32,
    pub context_handle: u32,
    pub progress_fence_gpu_va: u64,
    pub last_progress_fence: u64,
    pub submissions: u64,
}

impl WddmHwQueueEntry {
    const fn empty() -> Self {
        Self {
            configuration: queue::Configuration::EMPTY,
            in_use: false,
            handle: 0,
            context_handle: 0,
            progress_fence_gpu_va: 0,
            last_progress_fence: 0,
            submissions: 0,
        }
    }
}

/// WDDM 2.0 CPU host aperture page mapping (`DxgkDdiMapCpuHostAperture`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuHostApertureMap {
    pub in_use: bool,
    pub alloc_handle: u64,
    pub aperture_offset_pages: u64,
    pub page_count: u64,
}

impl CpuHostApertureMap {
    const fn empty() -> Self {
        Self {
            in_use: false,
            alloc_handle: 0,
            aperture_offset_pages: 0,
            page_count: 0,
        }
    }
}

/// One-based segment IDs from fill_segment_descriptor4.
pub const WDDM_SEGMENT_VRAM: u32 = crate::segments::LOCAL;
pub const WDDM_SEGMENT_APERTURE: u32 = crate::segments::APERTURE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WddmDeviceEntry {
    context_cap: u8,
    process: u32,
    pub in_use: bool,
    pub handle: u32,
    pub flags: u32,
}

impl WddmDeviceEntry {
    const fn empty() -> Self {
        Self {
            context_cap: 0,
            process: 0,
            in_use: false,
            handle: 0,
            flags: 0,
        }
    }
}

/// Return the first internal ID only after every allocation succeeds. The
/// successful prefix identifies exactly the records this call owns. As in
/// 621.01 at 0x1418c823f, release these in ascending allocation order.
/// The failing creator must clean up any unpublished state of its own.
pub fn create_allocation_batch<C, T, E>(
    ctx: &mut C,
    infos: &mut [T],
    mut create: impl FnMut(&mut C, &mut T) -> Result<u32, E>,
    mut release: impl FnMut(&mut C, &mut T),
) -> Result<Option<u32>, E> {
    let mut first = None;
    for index in 0..infos.len() {
        match create(ctx, &mut infos[index]) {
            Ok(handle) => {
                first.get_or_insert(handle);
            }
            Err(err) => {
                for owned in &mut infos[..index] {
                    release(ctx, owned);
                }
                return Err(err);
            }
        }
    }
    Ok(first)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WddmAllocationDesc {
    pub device_handle: u32,
    pub size: u64,
    pub alignment: u32,
    pub prefer_vram: bool,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WddmAllocationEntry {
    pub in_use: bool,
    pub handle: u32,
    pub device_handle: u32,
    pub size: u64,
    pub alignment: u32,
    pub segment_id: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WddmContextEntry {
    policy: context::Policy,
    system: bool,
    // Copied under the adapter state lock. Paging must never borrow the
    // live hardware manager or create DMA objects while updating a root.
    root_pa: u64,
    directory: Option<directory::Binding>,
    private_pde: u64,
    gp: GpContext,
    gp_owner: u32,
    gp_valid: bool,
    standalone: u32,
    pub in_use: bool,
    pub handle: u32,
    pub device_handle: u32,
    pub node_ordinal: u32,
    pub engine_affinity: u32,
    pub last_fence_id: u32,
    pub preempt_fence_id: u32,
}

impl WddmContextEntry {
    const fn empty() -> Self {
        Self {
            policy: context::Policy {
                class: 0,
                grants: 0,
                primary_flags: 0,
                limit_ms: 0,
            },
            system: false,
            gp: GpContext {
                mode: 0,
                index: 0,
                name: 0,
                parent: 0,
            },
            root_pa: 0,
            directory: None,
            private_pde: 0,
            gp_owner: 0,
            gp_valid: false,
            standalone: 0,
            in_use: false,
            handle: 0,
            device_handle: 0,
            node_ordinal: 0,
            engine_affinity: 1,
            last_fence_id: 0,
            preempt_fence_id: 0,
        }
    }
}

/// Classified `DxgkDdiSetPowerState` target per 621.01 `14194bf40`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PowerTarget {
    /// `HardwareUid == 0`: diagnostic only, return success without transition.
    Skip,
    /// `HardwareUid == 0xFFFF_FFFF`: adapter power transition (`14194c1b0`).
    Adapter {
        internal_state: u32,
        device_state: u32,
        action: u32,
    },
    /// Nonzero child UID: child-device transition (`+0x1d8 -> +0x3b0`).
    Child {
        uid: u32,
        internal_state: u32,
        device_state: u32,
    },
}

/// Steps emitted by `AdapterPowerMachine::transition` (`14194c1b0`) in exact 621.01 order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PowerTransitionStep {
    /// Early specialized D0 path (`v1b8(2)`): skips normal publication.
    EarlyRestore,
    /// Power-manager notification (`140deb0f0` / `140deaff0`).
    NotifyManager { new_state: u32, action: u32 },
    /// Subsystem notification (`+0x5270 -> 141975a20`).
    NotifySubsystem {
        new_state: u32,
        old_state: u32,
        action: u32,
    },
    /// Display notification (`v1d8().v3c0()`).
    NotifyDisplay {
        new_state: u32,
        old_state: u32,
        action: u32,
    },
    /// `+0x110` (`140dfaff0 -> 1400e58e0`): invoked only when `power_active_bit3` is clear.
    EnableLower,
    /// `+0x118` (`140dfafb0 -> 1400e56d0`): invoked only when `power_active_bit3` is set.
    DisableLower,
    /// Lower power operation (`v1c0` / `140de5290`) with selected code.
    LowerOp { code: u32, state: u32 },
}

/// 621.01 P08/P09 (`14194c1b0`, `140dfaff0`, `140dfafb0`) adapter power state machine:
/// models exact commit-before-vs-after lower-operation ordering, `+0xc2c` bit 3 latch
/// semantics (set even on lower failure), and `+0x1990..+0x19a0` lower code selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdapterPowerMachine {
    pub current_state: u32,
    pub previous_state: u32,
    pub flag_250: bool,
    pub phase_254: u32,
    pub power_active_bit3: bool,
    pub selectors: [u32; 5],
}

impl AdapterPowerMachine {
    pub const INVALID_INTERNAL_STATE: u32 = 0x57;
    pub const OVERRIDE_CODE_400: u32 = 0x400;

    pub const fn new() -> Self {
        Self {
            current_state: 1,
            previous_state: 1,
            flag_250: false,
            phase_254: 1,
            power_active_bit3: false,
            selectors: [0; 5],
        }
    }

    /// Executes 621.01 `14194c1b0` transition ordering for `internal_state` in `1..=6`.
    /// Returns `Err(0x57)` without mutating state for out-of-range internal states.
    pub fn transition(
        &mut self,
        internal_state: u32,
        action: u32,
        early_restore: bool,
        override_400: bool,
        mut on_step: impl FnMut(PowerTransitionStep, &Self) -> bool,
    ) -> Result<(), u32> {
        if !(1..=6).contains(&internal_state) {
            return Err(Self::INVALID_INTERNAL_STATE);
        }
        match internal_state {
            1 => {
                if early_restore {
                    let _ = on_step(PowerTransitionStep::EarlyRestore, self);
                    return Ok(());
                }
                // 140dfaff0: invoke 1400e58e0 only when bit 3 is clear, and set bit 3
                // unconditionally even if the lower call fails.
                if !self.power_active_bit3 {
                    let _ = on_step(PowerTransitionStep::EnableLower, self);
                    self.power_active_bit3 = true;
                }
                // 14194c4f6..513: commit previous/current/+0x250/+0x254 BEFORE notifications.
                let old = self.current_state;
                self.previous_state = old;
                self.current_state = 1;
                self.flag_250 = false;
                self.phase_254 = 1;
                let _ = on_step(
                    PowerTransitionStep::NotifyManager {
                        new_state: 1,
                        action,
                    },
                    self,
                );
                let _ = on_step(
                    PowerTransitionStep::NotifySubsystem {
                        new_state: 1,
                        old_state: old,
                        action,
                    },
                    self,
                );
                let _ = on_step(
                    PowerTransitionStep::NotifyDisplay {
                        new_state: 1,
                        old_state: old,
                        action,
                    },
                    self,
                );
                Ok(())
            }
            2..=5 => {
                let old = self.current_state;
                let _ = on_step(
                    PowerTransitionStep::NotifyManager {
                        new_state: internal_state,
                        action,
                    },
                    self,
                );
                let _ = on_step(
                    PowerTransitionStep::NotifySubsystem {
                        new_state: internal_state,
                        old_state: old,
                        action,
                    },
                    self,
                );
                let _ = on_step(
                    PowerTransitionStep::NotifyDisplay {
                        new_state: internal_state,
                        old_state: old,
                        action,
                    },
                    self,
                );
                if self.power_active_bit3 {
                    let _ = on_step(PowerTransitionStep::DisableLower, self);
                    self.power_active_bit3 = false;
                }
                // 14194c741..74d: commit state BEFORE lower operation.
                self.previous_state = old;
                self.current_state = internal_state;
                let code = if override_400 {
                    Self::OVERRIDE_CODE_400
                } else {
                    self.selectors[(internal_state - 2) as usize]
                };
                let _ = on_step(
                    PowerTransitionStep::LowerOp {
                        code,
                        state: internal_state,
                    },
                    self,
                );
                Ok(())
            }
            6 => {
                let old = self.current_state;
                // 14194c8fb..952: shutdown notifies subsystem and display (not manager).
                let _ = on_step(
                    PowerTransitionStep::NotifySubsystem {
                        new_state: 6,
                        old_state: old,
                        action,
                    },
                    self,
                );
                let _ = on_step(
                    PowerTransitionStep::NotifyDisplay {
                        new_state: 6,
                        old_state: old,
                        action,
                    },
                    self,
                );
                if self.power_active_bit3 {
                    let _ = on_step(PowerTransitionStep::DisableLower, self);
                    self.power_active_bit3 = false;
                }
                // 14194c971..9f5: lower op runs BEFORE committing state 6.
                let code = self.selectors[4];
                let _ = on_step(PowerTransitionStep::LowerOp { code, state: 6 }, self);
                self.previous_state = old;
                self.current_state = 6;
                Ok(())
            }
            _ => Err(Self::INVALID_INTERNAL_STATE),
        }
    }
}

impl Default for AdapterPowerMachine {
    fn default() -> Self {
        Self::new()
    }
}

/// 621.01 P16 (`140e49070 -> 140e2ea70`) and P17 (`14197b9c0 -> 1418afd00`)
/// power-component runtime dispatch contracts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PowerComponentRuntime {
    pub capability_enabled: bool,
    pub manager_present: bool,
    pub component_count: u32,
}

impl PowerComponentRuntime {
    pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
    pub const STATUS_INSUFFICIENT_RESOURCES: u32 = 0xC000_009A;
    pub const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;

    /// Outer wrapper status translation (`140e4918c`, `14197bb42`):
    /// maps `STATUS_NOT_SUPPORTED` (`0xC000_00BB`) to `STATUS_INVALID_PARAMETER`
    /// (`0xC000_000D`), passing all other statuses through unchanged.
    pub const fn translate_wrapper_status(status: u32) -> u32 {
        if status == Self::STATUS_NOT_SUPPORTED {
            Self::STATUS_INVALID_PARAMETER
        } else {
            status
        }
    }

    /// P16 worker (`140e2ea70`) + wrapper (`140e49070`):
    /// truncates `component_index` to `u16`, rejects `u16 >= component_count`
    /// and signed `(f_state as i32) >= 2`, and translates disabled capability
    /// (`0xC000_00BB`) to `0xC000_000D`.
    pub fn set_f_state(
        self,
        adapter_present: bool,
        component_index: u32,
        f_state: u32,
        mut apply: impl FnMut(u16, u32),
    ) -> u32 {
        if !adapter_present {
            return Self::STATUS_INVALID_PARAMETER;
        }
        let raw = if !self.capability_enabled {
            Self::STATUS_NOT_SUPPORTED
        } else if !self.manager_present {
            Self::STATUS_INVALID_PARAMETER
        } else {
            let idx = component_index as u16;
            if u32::from(idx) >= self.component_count || (f_state as i32) >= 2 {
                Self::STATUS_INVALID_PARAMETER
            } else {
                apply(idx, f_state);
                0
            }
        };
        Self::translate_wrapper_status(raw)
    }

    /// P17 worker (`1418afd00`) + wrapper (`14197b9c0`):
    /// null adapter/GUID -> `0xC000_000D`, disabled capability -> `0xC000_000D`,
    /// missing manager -> `0xC000_009A` (passed through unchanged). When active,
    /// invokes `dispatch(guid)` and returns `0` (`STATUS_SUCCESS`); the caller's
    /// `dispatch` callback is responsible for matching recognized GUIDs and
    /// ignoring unknown ones.
    pub fn control_request(
        self,
        adapter_present: bool,
        guid: Option<[u8; 16]>,
        mut dispatch: impl FnMut([u8; 16]),
    ) -> u32 {
        let Some(guid) = guid else {
            return Self::STATUS_INVALID_PARAMETER;
        };
        if !adapter_present {
            return Self::STATUS_INVALID_PARAMETER;
        }
        let raw = if !self.capability_enabled {
            Self::STATUS_NOT_SUPPORTED
        } else if !self.manager_present {
            Self::STATUS_INSUFFICIENT_RESOURCES
        } else {
            dispatch(guid);
            0
        };
        Self::translate_wrapper_status(raw)
    }
}

/// 621.01 P13 (`14194b210`): system power-source query (`ZwPowerInformation(5)`),
/// `+0xba8` propagation, and per-target RM `0x2080_205b` dispatch continuing
/// across individual failures.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PowerSourcePropagation {
    pub flag_3b6c_bit3: bool,
    pub target_count: usize,
}

impl PowerSourcePropagation {
    pub const RM_CTRL_POWER_SOURCE: u32 = 0x2080_205b;

    /// `14194b265..283`: `AcOnLine != 0` -> RM payload `0` (AC); `0` -> `1` (DC).
    pub const fn rm_payload(ac_online: bool) -> [u8; 4] {
        (if ac_online { 0u32 } else { 1u32 }).to_le_bytes()
    }

    /// Runs P13 propagation: exits immediately if `flag_3b6c_bit3` is set or
    /// `query_status != 0` (including positive nonzero statuses), notifies
    /// `+0xba8` with `ac_online`, then issues `0x2080_205b` for every target in
    /// `0..target_count`, continuing after individual failures. Returns the
    /// number of targets dispatched.
    pub fn run(
        self,
        query_status: i32,
        ac_online: bool,
        mut notify_manager: impl FnMut(bool),
        mut issue_rm: impl FnMut(usize, [u8; 4]) -> bool,
    ) -> usize {
        if self.flag_3b6c_bit3 || query_status != 0 {
            return 0;
        }
        notify_manager(ac_online);
        let payload = Self::rm_payload(ac_online);
        for i in 0..self.target_count {
            let _ = issue_rm(i, payload);
        }
        self.target_count
    }
}

/// Core WDDM miniport state machine owned per adapter.
pub struct WddmState {
    next_device_handle: u32,
    next_alloc_handle: u32,
    system_context: u32,
    system_process: u32,
    system_device: u32,
    registration: [publication::Registration; MAX_WDDM_PROCESSES],
    next_context_handle: u32,
    next_process_handle: u32,
    next_hw_queue_handle: u32,
    pub power_state: u32,
    pub internal_power_state: u32,
    pub power_machine: AdapterPowerMachine,
    pub sleep_hibernate_gated: bool,
    pub stable_power_state: bool,
    pub interrupt_mask: u32,
    pub paging_ops_built: u64,
    pub page_table_updates: u64,
    pub commands_submitted: u64,
    pub virtual_commands_submitted: u64,
    pub hw_queue_submissions: u64,
    pub preemptions: u64,
    pub interrupts_notified: u64,
    pub dpcs_completed: u64,
    pub last_completed_fence: u32,
    pub watchdog: RcWatchdog,
    pub sync_timeline: SyncTimeline,
    devices: [WddmDeviceEntry; MAX_WDDM_DEVICES],
    contexts: [WddmContextEntry; MAX_WDDM_CONTEXTS],
    processes: [VaSpace; MAX_WDDM_PROCESSES],
    hw_queues: [WddmHwQueueEntry; MAX_WDDM_HW_QUEUES],
    host_aperture_maps: [CpuHostApertureMap; MAX_HOST_APERTURE_MAPS],
    pending_fences: [PendingFenceInterrupt; MAX_PENDING_FENCES],
}

impl WddmState {
    pub const fn new() -> Self {
        Self {
            next_device_handle: 0xD000_0001,
            next_alloc_handle: 0xA000_0001,
            system_context: 0,
            system_process: 0,
            system_device: 0,
            registration: [publication::Registration::EMPTY; MAX_WDDM_PROCESSES],
            next_context_handle: 0xC000_0001,
            next_process_handle: 0xB000_0001,
            next_hw_queue_handle: 0xE000_0001,
            power_state: 1, // PowerDeviceD0
            internal_power_state: 1,
            power_machine: AdapterPowerMachine::new(),
            sleep_hibernate_gated: false,
            stable_power_state: false,
            interrupt_mask: 0,
            paging_ops_built: 0,
            page_table_updates: 0,
            commands_submitted: 0,
            virtual_commands_submitted: 0,
            hw_queue_submissions: 0,
            preemptions: 0,
            interrupts_notified: 0,
            dpcs_completed: 0,
            last_completed_fence: 0,
            watchdog: RcWatchdog::new(),
            sync_timeline: SyncTimeline::new(),
            devices: [WddmDeviceEntry::empty(); MAX_WDDM_DEVICES],
            contexts: [WddmContextEntry::empty(); MAX_WDDM_CONTEXTS],
            processes: [VaSpace::empty(); MAX_WDDM_PROCESSES],
            hw_queues: [WddmHwQueueEntry::empty(); MAX_WDDM_HW_QUEUES],
            host_aperture_maps: [CpuHostApertureMap::empty(); MAX_HOST_APERTURE_MAPS],
            pending_fences: [PendingFenceInterrupt::empty(); MAX_PENDING_FENCES],
        }
    }

    /// Initializes a zero-filled `WddmState` in-place with zero stack allocation.
    pub fn init_zeroed(&mut self) {
        self.next_device_handle = 0xD000_0001;
        self.next_alloc_handle = 0xA000_0001;
        self.next_context_handle = 0xC000_0001;
        self.next_process_handle = 0xB000_0001;
        self.next_hw_queue_handle = 0xE000_0001;
        self.power_state = 1; // D0
        self.internal_power_state = 1;
        self.power_machine = AdapterPowerMachine::new();
        self.sleep_hibernate_gated = false;
        self.stable_power_state = false;
        self.watchdog = RcWatchdog::new();
        self.sync_timeline = SyncTimeline::new();
    }

    #[inline(never)]
    pub fn create_device(&mut self, flags: u32) -> Result<u32, NvStatus> {
        self.create_device_for_process(flags, 0)
    }

    /// DXGKARG_CREATEDEVICE.hKmdProcess, consumed at 621.01 0x141920f72.
    #[inline(never)]
    pub fn create_device_for_process(&mut self, flags: u32, process: u32) -> Result<u32, NvStatus> {
        if process != 0
            && !self
                .processes
                .iter()
                .any(|p| p.in_use && p.process_handle == process)
        {
            return Err(NvStatus::INVALID_CLIENT);
        }
        let slot = self
            .devices
            .iter_mut()
            .find(|d| !d.in_use)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let handle = self.next_device_handle;
        self.next_device_handle = self.next_device_handle.wrapping_add(1);
        // 141920ff7 assigns on successful creation only.
        if flags & 1 != 0 {
            self.system_device = handle;
        }
        *slot = WddmDeviceEntry {
            context_cap: 0,
            process,
            in_use: true,
            handle,
            flags,
        };
        Ok(handle)
    }

    #[inline(never)]
    pub fn destroy_device(&mut self, device_handle: u32) -> NvStatus {
        let Some(dev) = self
            .devices
            .iter_mut()
            .find(|d| d.in_use && d.handle == device_handle)
        else {
            return NvStatus::OBJECT_NOT_FOUND;
        };
        // 141921584 tests D.vD8 without a pointer comparison.
        if dev.flags & 1 != 0 {
            self.system_device = 0;
        }
        let owner = dev.process;
        *dev = WddmDeviceEntry::empty();
        // Count the surviving links under the same state lock as unlink.
        // Unlike device publication this eviction *does* compare identity.
        if owner != 0
            && owner == self.system_process
            && !self.devices.iter().any(|d| d.in_use && d.process == owner)
        {
            self.system_process = 0;
        }
        for c in &mut self.contexts {
            if c.in_use && c.device_handle == device_handle {
                if c.system {
                    self.system_context = 0;
                }
                *c = WddmContextEntry::empty();
            }
        }
        NvStatus::OK
    }

    #[inline(never)]
    pub fn create_allocation(
        &mut self,
        desc: &WddmAllocationDesc,
    ) -> Result<WddmAllocationEntry, NvStatus> {
        if desc.device_handle != 0
            && !self
                .devices
                .iter()
                .any(|d| d.in_use && d.handle == desc.device_handle)
        {
            return Err(NvStatus::INVALID_CLIENT);
        }
        let handle = self.next_alloc_handle;
        self.next_alloc_handle = self.next_alloc_handle.wrapping_add(1);
        let align = desc.alignment.max(0x1000);
        let aligned_size =
            (desc.size.max(0x1000).saturating_add(u64::from(align) - 1)) & !(u64::from(align) - 1);
        let entry = WddmAllocationEntry {
            in_use: true,
            handle,
            device_handle: desc.device_handle,
            size: aligned_size,
            alignment: align,
            segment_id: if desc.prefer_vram {
                WDDM_SEGMENT_VRAM
            } else {
                WDDM_SEGMENT_APERTURE
            },
            width: desc.width,
            height: desc.height,
            pitch: desc.pitch,
            format: desc.format,
        };
        // The caller keeps this record in the nonpaged allocation itself.
        // Device teardown does not own the adapter's allocation reference.
        Ok(entry)
    }

    #[inline(never)]
    pub fn create_context(
        &mut self,
        device_handle: u32,
        node_ordinal: u32,
        engine_affinity: u32,
    ) -> Result<u32, NvStatus> {
        if !self
            .devices
            .iter()
            .any(|d| d.in_use && d.handle == device_handle)
        {
            return Err(NvStatus::INVALID_CLIENT);
        }
        let slot = self
            .contexts
            .iter_mut()
            .find(|c| !c.in_use)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let handle = self.next_context_handle;
        self.next_context_handle = self.next_context_handle.wrapping_add(1);
        *slot = WddmContextEntry {
            policy: context::Policy::default(),
            system: false,
            gp: GpContext::default(),
            root_pa: 0,
            directory: None,
            private_pde: 0,
            gp_owner: 0,
            gp_valid: false,
            standalone: 0,
            in_use: true,
            handle,
            device_handle,
            node_ordinal,
            engine_affinity: engine_affinity.max(1),
            last_fence_id: 0,
            preempt_fence_id: 0,
        };
        Ok(handle)
    }

    /// Caller serializes this with device creation and destruction.
    /// 141927aa0 chooses once per device, even across context teardown.
    pub fn select_context_cap(&mut self, device: u32, requested: bool) -> bool {
        let Some(dev) = self
            .devices
            .iter_mut()
            .find(|d| d.in_use && d.handle == device)
        else {
            return false;
        };
        let choice = if requested { 1 } else { 2 };
        if dev.context_cap == 0 {
            dev.context_cap = choice;
        }
        dev.context_cap == choice
    }

    /// 140e0f13a..279 and 140e1cca0. Name uniqueness is evaluated
    /// in the device and physical namespace before comparing the node.
    pub fn has_context_peer(&self, handle: u32, name: u32) -> bool {
        let Some(from) = self
            .contexts
            .iter()
            .find(|c| c.in_use && c.handle == handle)
        else {
            return false;
        };
        self.gp_by_name(from, name)
            .is_some_and(|i| self.contexts[i].node_ordinal == from.node_ordinal)
    }

    pub fn set_context_policy(&mut self, handle: u32, policy: context::Policy) {
        if let Some(c) = self
            .contexts
            .iter_mut()
            .find(|c| c.in_use && c.handle == handle)
        {
            c.policy = policy;
        }
    }

    pub fn context_policy(&self, handle: u32) -> Option<context::Policy> {
        self.contexts
            .iter()
            .find(|c| c.in_use && c.handle == handle)
            .map(|c| c.policy)
    }

    pub fn context_count(&self) -> u32 {
        self.contexts.iter().filter(|c| c.in_use).count() as u32
    }

    /// One exposed physical adapter. The slot at +6740 is indexed
    /// independently of the logical node. A class-zero teardown
    /// clears it unconditionally (1419043c0 and 14190a79f).
    pub fn publish_system_context(&mut self, handle: u32) -> bool {
        let Some(c) = self
            .contexts
            .iter_mut()
            .find(|c| c.in_use && c.handle == handle)
        else {
            return false;
        };
        c.system = true;
        self.system_context = handle;
        true
    }

    pub fn system_context(&self) -> Option<u32> {
        (self.system_context != 0).then_some(self.system_context)
    }

    /// 621.01 0x140e1cca0: the private ID lives in the device's
    /// namespace. Never interpret it as a kernel context handle.
    fn gp_by_name(&self, from: &WddmContextEntry, name: u32) -> Option<usize> {
        let mut found = None;
        for (i, c) in self.contexts.iter().enumerate() {
            if c.in_use
                && c.device_handle == from.device_handle
                && c.gp_valid
                && c.gp.name == name
                && c.engine_affinity.trailing_zeros() == from.engine_affinity.trailing_zeros()
            {
                if found.is_some() {
                    return None;
                }
                found = Some(i);
            }
        }
        found
    }

    /// Register after validation, while the device context list is locked.
    /// An ordinary owner can be promoted by the first child. Persist the
    /// resolved handle so reusing a private name cannot adopt old children.
    #[inline(never)]
    pub fn bind_gp(&mut self, handle: u32, gp: GpContext) -> bool {
        let Some(at) = self
            .contexts
            .iter()
            .position(|c| c.in_use && c.handle == handle)
        else {
            return false;
        };
        let from = &self.contexts[at];
        if from.gp_valid {
            return false;
        }
        let mut owner = handle;
        match gp.mode {
            0 => {}
            1 => {
                if gp.parent != 0 || gp.index != 0 {
                    return false;
                }
            }
            2..=4 => {
                if gp.index == 0 || gp.index as usize >= GP_CHANNELS {
                    return false;
                }
                let Some(idx) = self.gp_by_name(from, gp.parent) else {
                    return false;
                };
                let parent = &self.contexts[idx];
                if parent.gp.mode > 1
                    || self.contexts.iter().any(|other| {
                        other.in_use
                            && other.gp_valid
                            && other.gp_owner == parent.handle
                            && other.handle != parent.handle
                            && other.gp.index == gp.index
                    })
                {
                    return false;
                }
                owner = parent.handle;
                // 0x141983450 and 0x141985372. Slot zero stays on the
                // original channel even if the mode-zero hint was 15.
                self.contexts[idx].gp.mode = 1;
                self.contexts[idx].gp.index = 0;
            }
            _ => return false,
        }
        let c = &mut self.contexts[at];
        c.gp = gp;
        c.gp_valid = true;
        c.gp_owner = owner;
        true
    }

    pub fn effective_gp(&self, handle: u32, redirect: Option<u32>) -> Option<(u32, GpContext)> {
        let c = self
            .contexts
            .iter()
            .find(|c| c.in_use && c.handle == handle)?;
        if let Some(id) = redirect {
            let target = &self.contexts[self.gp_by_name(c, id)?];
            if target.handle == handle {
                return None;
            }
            return Some((target.handle, target.gp));
        }
        Some((handle, c.gp))
    }

    /// Bit zero denotes the independent producer. Other bits describe
    /// active descriptor slots 1..15 under the same live owner. No bit
    /// denotes the base channel, which is already provisioned.
    #[inline(never)]
    pub fn gp_members(&self, handle: u32) -> u32 {
        let Some(ctx) = self
            .contexts
            .iter()
            .find(|c| c.in_use && c.handle == handle && c.gp_valid)
        else {
            return 0;
        };
        if !ctx.gp.indexed() {
            return ctx.standalone;
        }
        let mut mask = 1;
        for c in &self.contexts {
            if c.in_use && c.gp_valid && c.gp_owner == ctx.gp_owner && c.handle != ctx.gp_owner {
                mask |= 1 << c.gp.index;
            }
        }
        mask
    }

    pub fn set_standalone_members(&mut self, handle: u32, wire: &[u8]) {
        self.publish_standalone_members(handle, ordinary_members(wire));
    }

    pub fn publish_standalone_members(&mut self, handle: u32, members: u32) {
        if let Some(c) = self
            .contexts
            .iter_mut()
            .find(|c| c.in_use && c.handle == handle && c.gp_valid && matches!(c.gp.mode, 0 | 4))
        {
            c.standalone = members;
        }
    }
    /// The context handle and process handle are in distinct namespaces.
    /// Publish only fully encoded entries for a live owner. Multiple contexts
    /// can share one process root and must agree on its private subtree.
    #[inline(never)]
    pub fn publish_context_root(
        &mut self,
        context: u32,
        pa: u64,
        pde: u64,
    ) -> Result<(), NvStatus> {
        if pa == 0 || pa & 4095 != 0 || pde == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let i = self
            .contexts
            .iter()
            .position(|c| c.in_use && c.handle == context)
            .ok_or(NvStatus::OBJECT_NOT_FOUND)?;
        let owner = self
            .devices
            .iter()
            .find(|d| d.in_use && d.handle == self.contexts[i].device_handle)
            .ok_or(NvStatus::INVALID_CLIENT)?
            .process;
        if self.private_root_entry(pa).is_some_and(|prev| prev != pde) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if owner != 0 {
            let process = self
                .processes
                .iter_mut()
                .find(|p| p.in_use && p.process_handle == owner)
                .ok_or(NvStatus::INVALID_CLIENT)?;
            // The hardware PDB is the wrapper PD4, never this PD2. The
            // live path orders invalidation after writing the subtree.
            process
                .set_root_page_table(pa, Aperture::SystemCoherent)
                .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        }
        if self.contexts[i].root_pa != pa {
            self.contexts[i].directory = None;
        }
        self.contexts[i].root_pa = pa;
        self.contexts[i].private_pde = pde;
        Ok(())
    }

    pub fn private_root_entry(&self, pa: u64) -> Option<u64> {
        self.contexts
            .iter()
            .find(|c| c.in_use && c.root_pa == pa && c.private_pde != 0)
            .map(|c| c.private_pde)
    }

    pub fn withdraw_context_root(&mut self, context: u32) {
        if let Some(c) = self
            .contexts
            .iter_mut()
            .find(|c| c.in_use && c.handle == context)
        {
            c.root_pa = 0;
            c.directory = None;
            c.private_pde = 0;
        }
    }

    #[inline(never)]
    pub fn destroy_context(&mut self, context_handle: u32) -> NvStatus {
        for c in &mut self.contexts {
            if c.in_use && c.handle == context_handle {
                if c.system {
                    self.system_context = 0;
                }
                *c = WddmContextEntry::empty();
                return NvStatus::OK;
            }
        }
        NvStatus::OBJECT_NOT_FOUND
    }

    #[inline(never)]
    pub fn record_paging_op(&mut self) {
        self.paging_ops_built = self.paging_ops_built.saturating_add(1);
    }

    #[inline(never)]
    pub fn submit_command(
        &mut self,
        context_handle: u32,
        fence_id: u32,
        is_virtual: bool,
    ) -> NvStatus {
        if let Some(ctx) = self
            .contexts
            .iter_mut()
            .find(|c| c.in_use && c.handle == context_handle)
        {
            ctx.last_fence_id = fence_id;
        }
        if is_virtual {
            self.virtual_commands_submitted = self.virtual_commands_submitted.saturating_add(1);
        } else {
            self.commands_submitted = self.commands_submitted.saturating_add(1);
        }
        NvStatus::OK
    }

    #[inline(never)]
    pub fn preempt_command(&mut self, _preempt_fence_id: u32) -> NvStatus {
        self.preemptions = self.preemptions.saturating_add(1);
        NvStatus::OK
    }

    #[inline(never)]
    pub fn control_interrupt(&mut self, interrupt_type: u32, enable: bool) -> NvStatus {
        let Some(bit) = 1u32.checked_shl(interrupt_type) else {
            return NvStatus::INVALID_ARGUMENT;
        };
        if enable {
            self.interrupt_mask |= bit;
        } else {
            self.interrupt_mask &= !bit;
        }
        NvStatus::OK
    }

    /// 621.01 P12 (`141889250`, `14194b8f0`, `14194b740`): RM control command
    /// `0x2080_206f` payload (`[4, 3, 0]` to enable, `[4, 0, 0]` to disable).
    pub const RM_CTRL_STABLE_POWER_STATE: u32 = 0x2080_206f;

    pub fn stable_power_payload(enable: bool) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[0..4].copy_from_slice(&4u32.to_le_bytes());
        out[4..8].copy_from_slice(&(if enable { 3u32 } else { 0u32 }).to_le_bytes());
        out
    }

    /// Exact 621.01 P12 state-machine semantics:
    /// - Only `raw_enable == 1` enables; every other value disables.
    /// - No idempotence guard: repeated calls reissue RM `0x2080_206f`.
    /// - Enable sets `stable_power_state = true` before iterating targets and
    ///   clears it on the first failure without rolling back earlier targets.
    /// - Disable clears `stable_power_state = false` only after all targets
    ///   succeed, retaining the prior value on failure.
    #[inline(never)]
    pub fn set_stable_power_state(
        &mut self,
        raw_enable: u32,
        targets: usize,
        mut issue: impl FnMut(usize, [u8; 12]) -> bool,
    ) -> bool {
        let enable = raw_enable == 1;
        let payload = Self::stable_power_payload(enable);
        if enable {
            self.stable_power_state = true;
            for i in 0..targets {
                if !issue(i, payload) {
                    self.stable_power_state = false;
                    return false;
                }
            }
            true
        } else {
            for i in 0..targets {
                if !issue(i, payload) {
                    return false;
                }
            }
            self.stable_power_state = false;
            true
        }
    }

    /// 621.01 P06/P07 (`14197cc70 -> 1418a38c0 -> 14194bf40`):
    /// adapter UID (`DISPLAY_ADAPTER_HW_ID = 0xFFFF_FFFF`) and sleep/hibernate
    /// rejection statuses (`0xC000_02C2`, `0xC000_0411`).
    pub const DISPLAY_ADAPTER_HW_ID: u32 = 0xFFFF_FFFF;
    pub const STATUS_POWER_SLEEP_GATED: u32 = 0xC000_02C2;
    pub const STATUS_POWER_HIBERNATE_GATED: u32 = 0xC000_0411;

    /// Exact 621.01 `14194c079..c116` internal power-state mapping.
    pub const fn internal_power_state_for(
        device_power_state: u32,
        action_type: u32,
    ) -> Option<u32> {
        match device_power_state {
            1 => Some(1),
            2 => Some(2),
            3 => Some(3),
            4 => Some(match action_type {
                3 => 5,     // PowerActionHibernate
                4..=6 => 6, // ShutdownReset / Shutdown / ShutdownOff
                _ => 4,
            }),
            _ => None,
        }
    }

    /// Classifies a `DxgkDdiSetPowerState` request per 621.01 `14197cc70`/`14194bf40`:
    /// validates `device_power_state` in `1..=4`, applies the sleep/hibernate gate
    /// (`flag_3b6c_bit3 && !cap_bit1`) before UID handling regardless of target state,
    /// maps to internal state `1..=6`, and distinguishes `HardwareUid` `0` (skip),
    /// `0xFFFF_FFFF` (adapter), and child UIDs.
    pub const fn classify_power_transition(
        hardware_uid: u32,
        device_power_state: u32,
        action_type: u32,
        sleep_hibernate_gated: bool,
    ) -> Result<PowerTarget, u32> {
        let Some(internal_state) = Self::internal_power_state_for(device_power_state, action_type)
        else {
            return Err(0xC000_000D);
        };
        if sleep_hibernate_gated {
            if action_type == 2 {
                return Err(Self::STATUS_POWER_SLEEP_GATED);
            }
            if action_type == 3 {
                return Err(Self::STATUS_POWER_HIBERNATE_GATED);
            }
        }
        match hardware_uid {
            0 => Ok(PowerTarget::Skip),
            Self::DISPLAY_ADAPTER_HW_ID => Ok(PowerTarget::Adapter {
                internal_state,
                device_state: device_power_state,
                action: action_type,
            }),
            uid => Ok(PowerTarget::Child {
                uid,
                internal_state,
                device_state: device_power_state,
            }),
        }
    }

    #[inline(never)]
    pub fn apply_power_transition(
        &mut self,
        hardware_uid: u32,
        device_power_state: u32,
        action_type: u32,
        sleep_hibernate_gated: bool,
    ) -> Result<PowerTarget, u32> {
        let target = Self::classify_power_transition(
            hardware_uid,
            device_power_state,
            action_type,
            sleep_hibernate_gated,
        )?;
        if let PowerTarget::Adapter {
            internal_state,
            device_state,
            action,
        } = target
        {
            let _ = self
                .power_machine
                .transition(internal_state, action, false, false, |_, _| true);
            self.power_state = device_state;
            self.internal_power_state = self.power_machine.current_state;
        }
        Ok(target)
    }

    #[inline(never)]
    pub fn set_power_state(&mut self, device_power_state: u32) -> NvStatus {
        // Windows DEVICE_POWER_STATE: PowerDeviceD0=1 .. PowerDeviceD3=4
        if !(1..=4).contains(&device_power_state) {
            return NvStatus::INVALID_ARGUMENT;
        }
        self.power_state = device_power_state;
        NvStatus::OK
    }

    /// Creates a WDDM 2.0 per-process GPU `VaSpace` (`DxgkDdiCreateProcess`).
    #[inline(never)]
    pub fn create_process(&mut self, family: ArchFamily) -> Result<u32, NvStatus> {
        let index = self.allocate_process(family)?;
        Ok(self.processes[index].process_handle)
    }

    fn allocate_process(&mut self, family: ArchFamily) -> Result<usize, NvStatus> {
        let index = self
            .processes
            .iter()
            .position(|p| !p.in_use)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let slot = &mut self.processes[index];
        let handle = self.next_process_handle;
        self.next_process_handle = self.next_process_handle.wrapping_add(1);
        *slot = VaSpace::empty();
        slot.in_use = true;
        slot.process_handle = handle;
        slot.arch = Architecture::from_arch_family(family);
        Ok(index)
    }

    /// Destroys a WDDM 2.0 process `VaSpace` (`DxgkDdiDestroyProcess`).
    #[inline(never)]
    pub fn destroy_process(&mut self, process_handle: u32) -> NvStatus {
        let Some(index) = self
            .processes
            .iter()
            .position(|p| p.in_use && p.process_handle == process_handle)
        else {
            return NvStatus::OBJECT_NOT_FOUND;
        };
        if self.registration[index].token != 0 {
            return NvStatus::STATE_IN_USE;
        }
        self.detach_process(index);
        NvStatus::OK
    }

    /// Internal PDB storage for `family`. WDK sizing uses [`mmu::root_table_bytes`].
    pub const fn get_root_page_table_size(family: ArchFamily) -> u32 {
        match Architecture::from_arch_family(family).capability().format {
            1 | 2 => 0x1000,
            _ => 0x2000,
        }
    }

    /// Binds a root page directory base (`DxgkDdiSetRootPageTable`) and invalidates TLB.
    #[inline(never)]
    pub fn set_root_page_table(
        &mut self,
        process_handle: u32,
        pdb_pa: u64,
        aperture: Aperture,
        mmio: Option<&mut impl MmioAccess>,
    ) -> NvStatus {
        let Some(p) = self
            .processes
            .iter_mut()
            .find(|p| p.in_use && p.process_handle == process_handle)
        else {
            return NvStatus::OBJECT_NOT_FOUND;
        };
        if p.set_root_page_table(pdb_pa, aperture).is_err() {
            return NvStatus::INVALID_ARGUMENT;
        }
        if let Some(io) = mmio {
            mmu::invalidate_tlb(io, pdb_pa, aperture);
        }
        NvStatus::OK
    }

    /// Executes a `DxgkDdiBuildPagingBuffer` operation (`UpdatePageTable`, `TransferVirtual`, etc.),
    /// programming real GMMU PTEs into `pte_out` when mapping GPU virtual pages.
    #[inline(never)]
    pub fn build_paging_op(
        &mut self,
        op: u32,
        process_handle: u32,
        phys_base: u64,
        num_pages: usize,
        aperture: Aperture,
        pte_out: Option<&mut [u64]>,
    ) -> Result<u64, NvStatus> {
        let kind = PagingOperation::try_from(op)?;
        self.paging_ops_built = self.paging_ops_built.saturating_add(1);
        if kind == PagingOperation::UpdatePageTable && num_pages > 0 {
            let p = self
                .processes
                .iter_mut()
                .find(|p| p.in_use && p.process_handle == process_handle)
                .ok_or(NvStatus::OBJECT_NOT_FOUND)?;
            let va = p
                .map_range(phys_base, num_pages, K4, aperture, pte_out)
                .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
            self.page_table_updates = self.page_table_updates.saturating_add(1);
            return Ok(va);
        }
        Ok(0)
    }

    /// Total mapped CPU host aperture bytes across active mappings (`+0xd010`, B401).
    pub fn cpu_aperture_mapped_bytes(&self) -> u64 {
        let mut total = 0u64;
        for m in &self.host_aperture_maps {
            if m.in_use {
                total = total.saturating_add(m.page_count.saturating_mul(4096));
            }
        }
        total
    }

    /// Tracks a CPU aperture range. Hardware page programming is still outstanding.
    #[inline(never)]
    pub fn map_cpu_host_aperture(
        &mut self,
        alloc_handle: u64,
        aperture_offset_pages: u64,
        page_count: u64,
    ) -> NvStatus {
        let Some(slot) = self.host_aperture_maps.iter_mut().find(|m| !m.in_use) else {
            return NvStatus::INSUFFICIENT_RESOURCES;
        };
        *slot = CpuHostApertureMap {
            in_use: true,
            alloc_handle,
            aperture_offset_pages,
            page_count,
        };
        NvStatus::OK
    }

    /// Unmaps a CPU host aperture range (`DxgkDdiUnmapCpuHostAperture`).
    #[inline(never)]
    pub fn unmap_cpu_host_aperture(&mut self, aperture_offset_pages: u64) -> NvStatus {
        for m in &mut self.host_aperture_maps {
            if m.in_use && m.aperture_offset_pages == aperture_offset_pages {
                *m = CpuHostApertureMap::empty();
                return NvStatus::OK;
            }
        }
        NvStatus::OBJECT_NOT_FOUND
    }

    /// Creates a WDDM 2.4 Hardware Queue (`DxgkDdiCreateHwQueue`).
    #[inline(never)]
    pub fn create_hw_queue(
        &mut self,
        context_handle: u32,
        progress_fence_gpu_va: u64,
    ) -> Result<u32, NvStatus> {
        self.reserve_hw_queue(
            context_handle,
            progress_fence_gpu_va,
            queue::Configuration::EMPTY,
        )
    }

    /// Run under the adapter lock. Only inspect graphics queues owned by
    /// the same context. A failed allocation releases the reservation.
    #[inline(never)]
    pub fn create_configured_queue(
        &mut self,
        context_handle: u32,
        progress_fence_gpu_va: u64,
        request: queue::Request<'_>,
    ) -> Result<(u32, crate::scheduler::monitored_fence::Mode), NvStatus> {
        use crate::scheduler::monitored_fence::Mode;
        let has_graphics = self.hw_queues.iter().any(|q| {
            q.in_use
                && q.context_handle == context_handle
                && q.configuration.mode == Mode::Graphics3D
        });
        let config = queue::Configuration::select(
            request.flags,
            request.private,
            request.role,
            request.class,
            request.support,
            has_graphics,
        )
        .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let handle = self.reserve_hw_queue(context_handle, progress_fence_gpu_va, config)?;
        Ok((handle, config.mode))
    }

    #[inline(never)]
    fn reserve_hw_queue(
        &mut self,
        context_handle: u32,
        progress_fence_gpu_va: u64,
        configuration: queue::Configuration,
    ) -> Result<u32, NvStatus> {
        let slot = self
            .hw_queues
            .iter_mut()
            .find(|q| !q.in_use)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let handle = self.next_hw_queue_handle;
        self.next_hw_queue_handle = self.next_hw_queue_handle.wrapping_add(1);
        *slot = WddmHwQueueEntry {
            configuration,
            in_use: true,
            handle,
            context_handle,
            progress_fence_gpu_va,
            last_progress_fence: 0,
            submissions: 0,
        };
        Ok(handle)
    }

    /// Queue and parent are looked up under the same adapter lock. Reusing
    /// the parent's slot does not make the old queue a child of its replacement.
    pub fn hw_queue_context(&self, queue: u32) -> Option<u32> {
        self.hw_queue_parent(queue).map(|c| c.handle)
    }

    fn hw_queue_parent(&self, queue: u32) -> Option<&WddmContextEntry> {
        let owner = self
            .hw_queues
            .iter()
            .find(|q| q.in_use && q.handle == queue)?
            .context_handle;
        self.contexts.iter().find(|c| c.in_use && c.handle == owner)
    }

    /// Destroys a WDDM 2.4 Hardware Queue (`DxgkDdiDestroyHwQueue`).
    #[inline(never)]
    pub fn destroy_hw_queue(&mut self, hw_queue_handle: u32) -> NvStatus {
        for q in &mut self.hw_queues {
            if q.in_use && q.handle == hw_queue_handle {
                *q = WddmHwQueueEntry::empty();
                return NvStatus::OK;
            }
        }
        NvStatus::OBJECT_NOT_FOUND
    }

    // Only tests inject observations into this model. Production completion
    // is owned by the miniport's per-lane progress observer.
    #[cfg(test)]
    fn enqueue_pending_fence(&mut self, ev: PendingFenceInterrupt) {
        if let Some(slot) = self.pending_fences.iter_mut().find(|f| !f.valid) {
            *slot = ev;
        }
    }

    /// Resolve C and Q under the adapter lock. A recycled context slot
    /// never authorizes work for its former child. The single physical
    /// adapter profile has D+C2C bit 7 clear (1418d9c81).
    pub fn queue_submission_owner(
        &self,
        queue: u32,
    ) -> Option<(crate::scheduler::hw_queue::Lane, u32)> {
        let c = self.hw_queue_parent(queue)?;
        let lane = crate::scheduler::hw_queue::Lane::new(
            c.node_ordinal,
            c.engine_affinity.trailing_zeros(),
            0,
        );
        Some((lane, c.policy.class))
    }

    /// Submission statistics belong to an accepted descriptor. No
    /// engine register, timeline or interrupt is touched here.
    pub fn record_hw_submission(&mut self, queue: u32, progress: u64) {
        if let Some(q) = self
            .hw_queues
            .iter_mut()
            .find(|q| q.in_use && q.handle == queue)
        {
            q.last_progress_fence = progress;
            q.submissions = q.submissions.saturating_add(1);
            self.hw_queue_submissions = self.hw_queue_submissions.saturating_add(1);
        }
    }

    /// Pops the next pending fence interrupt for `DxgkDdiInterruptRoutine` -> `DxgkCbNotifyInterrupt`.
    #[inline(never)]
    pub fn take_pending_interrupt(&mut self) -> Option<PendingFenceInterrupt> {
        for slot in &mut self.pending_fences {
            if slot.valid {
                let ev = *slot;
                *slot = PendingFenceInterrupt::empty();
                self.interrupts_notified = self.interrupts_notified.saturating_add(1);
                if ev.fence_id != 0 {
                    self.last_completed_fence = ev.fence_id;
                }
                return Some(ev);
            }
        }
        None
    }

    /// Records a `DxgkDdiDpcRoutine` -> `DxgkCbNotifyDpc` completion pass.
    #[inline(never)]
    pub fn record_dpc_completed(&mut self) {
        self.dpcs_completed = self.dpcs_completed.saturating_add(1);
    }

    /// Handles `DxgkDdiResetFromTimeout` (TDR reset): clears stalled fences and marks TDR active.
    #[inline(never)]
    pub fn reset_from_timeout(&mut self) -> NvStatus {
        self.watchdog.begin_tdr_reset();
        for f in &mut self.pending_fences {
            *f = PendingFenceInterrupt::empty();
        }
        NvStatus::OK
    }

    /// Handles `DxgkDdiRestartFromTimeout` (TDR recovery complete).
    #[inline(never)]
    pub fn restart_from_timeout(&mut self) -> NvStatus {
        self.watchdog.complete_tdr_restart();
        NvStatus::OK
    }
}

impl Default for WddmState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_caps_use_the_vpr_byte_and_preserve_unrelated_fields() {
        for version in [0x2000, 0x20ff, 0x2100, 0x2600, 0x3300] {
            for setting in [0, 1, 2, 0xff, 0x101u32] {
                for length in [0x13, 0x14, 0x17, 0x18, 0x20] {
                    let caps = PhysicalAdapterCaps {
                        nodes: 0x10005,
                        paging: 0x20002,
                        handle: 13,
                        version,
                        vpr_setting: setting as u8,
                        vpr_node: 0x30004,
                    };
                    let mut out = [0x81u8; 32];
                    let mut expected = out;
                    let vpr = version >= 0x2100 && matches!(setting, 1 | 0x101);
                    let valid = length >= if vpr { 0x18 } else { 0x14 };
                    if valid {
                        expected[..4].copy_from_slice(&[5, 0, 2, 0]);
                        expected[8..16].copy_from_slice(&13u64.to_le_bytes());
                        expected[16] = if vpr {
                            0x8e
                        } else if version >= 0x2100 {
                            0x86
                        } else {
                            0x82
                        };
                        if vpr {
                            expected[20..24].copy_from_slice(&4u32.to_le_bytes());
                        }
                    }
                    assert_eq!(caps.write(&mut out[..length]).is_some(), valid);
                    assert_eq!(out, expected);
                }
            }
        }
    }

    fn simple_policy(attributes: u64, usage: u32, selector: u32) -> AllocationPolicy {
        let s = selector as u8;
        allocation_policy(
            attributes,
            usage,
            crate::segments::Selectors {
                read: s,
                write: s,
                preferred: s.isolate_lowest_one(),
                explicit: 0,
            },
            false,
            None,
        )
        .unwrap()
    }

    #[test]
    fn paging_dispatch_matches_wdk_26_and_621_rejections() {
        use PagingOperation::*;
        let rows = [
            (2, Discard),
            (5, MapAperture),
            (6, UnmapAperture),
            (8, TransferVirtual),
            (9, FillVirtual),
            (10, InitContextResource),
            (11, UpdatePageTable),
            (12, FlushTlb),
            (13, UpdateContextAllocation),
            (15, NotifyResidency),
            (16, SignalMonitoredFence),
        ];
        for (raw, op) in rows {
            assert_eq!(PagingOperation::try_from(raw), Ok(op));
            assert_eq!(op as u32, raw);
        }
        assert_eq!(PAGING_OP_FILL_VIRTUAL, 9);
        assert_eq!(PAGING_OP_TRANSFER_VIRTUAL, 8);
        for raw in [0, 1, 3, 4, 7, 17, 18, 19, 20, 21, 22, 23, 24, 25, u32::MAX] {
            assert_eq!(
                PagingOperation::try_from(raw),
                Err(NvStatus::INVALID_ARGUMENT)
            );
        }
        assert_eq!(PagingOperation::try_from(14), Err(NvStatus::NOT_SUPPORTED));
    }

    #[test]
    fn a_failed_gp_page_cannot_commit_any_ring() {
        let mut offsets = [0; GP_CHANNELS];
        offsets[0] = 0x1000;
        offsets[2] = 0x2000;
        let mut doorbells = 0;
        for bad in 0..=6 {
            let mut pieces = 0;
            let transfer = stage_gp_pages(0x1ff8, 21, &[2, 0, 3], &offsets, |page| {
                let (route, dst, count, va) = [
                    (GpRoute::Main, 0, 1, 0x2ff8),
                    (GpRoute::Main, 1, 1, 0x3000),
                    (GpRoute::Auxiliary(1), 0, 1, 0x3ff8),
                    (GpRoute::Auxiliary(1), 1, 2, 0x4000),
                    (GpRoute::Main, 2, 1, 0x1ff8),
                    (GpRoute::Main, 3, 20, 0x2000),
                ][pieces];
                assert_eq!(
                    page,
                    GpPage {
                        route,
                        va,
                        dst,
                        count
                    }
                );
                pieces += 1;
                if bad == pieces - 1 {
                    Err(6)
                } else {
                    Ok(())
                }
            });
            if transfer.is_ok() {
                doorbells += 1;
            }
            assert_eq!(pieces, (bad + 1).min(6));
            assert_eq!(doorbells, usize::from(bad == 6));
        }
        assert!(stage_gp_pages(0, 0, &[0], &offsets, |_| panic!()).is_ok());
        for invalid in [0, 0x2001, 1 << 47, (1 << 47) - 8, u64::MAX] {
            assert!(stage_gp_pages(invalid, 21, &[], &offsets, |_| panic!()).is_err());
        }
    }

    #[test]
    fn paging_observes_only_published_roots_and_keeps_the_last_owner() {
        let mut st = WddmState::new();
        let p = st.create_process(ArchFamily::Blackwell2).unwrap();
        let d = st.create_device_for_process(0, p).unwrap();
        let a = st.create_context(d, 0, 1).unwrap();
        let b = st.create_context(d, 2, 1).unwrap();
        let root = 0x1_aa7a_e000;
        assert_eq!(st.private_root_entry(root), None);
        assert_eq!(
            st.publish_context_root(p, root, 0x1004),
            Err(NvStatus::OBJECT_NOT_FOUND)
        );
        st.publish_context_root(a, root, 0x1004).unwrap();
        assert_eq!(
            st.processes
                .iter()
                .find(|v| v.process_handle == p)
                .unwrap()
                .root_pdb_pa,
            root
        );
        assert_eq!(st.private_root_entry(root as u32 as u64), None);
        assert!(st.publish_context_root(b, root, 0x2004).is_err());
        st.publish_context_root(b, root, 0x1004).unwrap();
        st.withdraw_context_root(a);
        assert_eq!(st.private_root_entry(root), Some(0x1004));
        st.destroy_context(b);
        assert_eq!(st.private_root_entry(root), None);
        st.publish_context_root(a, root, 0x2004).unwrap();
        st.destroy_device(d);
        assert_eq!(st.private_root_entry(root), None);
        st.destroy_process(p);
        assert_eq!(
            st.create_device_for_process(0, p),
            Err(NvStatus::INVALID_CLIENT)
        );
    }

    #[test]
    fn gr_partner_control_round_trip() {
        let mut scratch = [0xff; 0x154];
        let mut step = 0;
        let mut mock = |cmd: u32, p: &mut [u8]| {
            let (start, ids): (usize, &[u32]) = if step == 0 {
                assert_eq!((cmd, p.len()), (0x2080_0170, 0x154));
                (0, &[1, 8, 10, 18, 19, 51, 52, 61, 62, 74])
            } else {
                assert_eq!((cmd, p.len()), (0x2080_0147, 0x90));
                assert_eq!(&p[..8], &[1, 0, 0, 0, 0x6f, 0xca, 0, 0]);
                assert_eq!(p[8], step - 1);
                if step == 1 {
                    (12, &[1, 9, 10, 10, 19, 51, 62, 74])
                } else {
                    (12, &[61, 74])
                }
            };
            assert!(p[start..].iter().all(|&v| v == 0));
            p[start] = ids.len() as u8;
            for (chunk, id) in p[start + 4..].as_chunks_mut::<4>().0.iter_mut().zip(ids) {
                chunk.copy_from_slice(&id.to_le_bytes());
            }
            step += 1;
            true
        };
        assert_eq!(
            GrPartners::discover(&mut scratch, &mut mock),
            Some(GrPartners {
                primary: 10,
                secondary: 61
            })
        );
        assert_eq!(step, 3);
    }

    #[test]
    fn gr_partner_bounds_and_ambiguity() {
        let mut scratch = [0; 0x154];
        for count in [0, 2, 33] {
            let answer = GrPartners::discover(&mut scratch, |cmd, p| {
                let at = if cmd == 0x2080_0170 { 0 } else { 12 };
                p[at] = if at == 0 { 2 } else { count };
                p[at + 4] = 9;
                p[at + 8] = 18;
                true
            });
            assert_eq!(
                answer,
                (count <= 32).then_some(GrPartners {
                    primary: 11,
                    secondary: 0
                })
            );
        }
        assert_eq!(
            GrPartners::discover(&mut scratch, |_, p| {
                p[0] = 85;
                true
            }),
            None
        );
        assert_eq!(GrPartners::discover(&mut scratch, |_, _| false), None);
    }

    #[test]
    fn gr_role_mock_flags_first_extra_missing_or_different_object() {
        // Compare at the production allocation boundary. Only a mismatch
        // needs to carry the position and expected/observed request.
        let check = |role, secondary, expected: &[(u32, u32)]| {
            let mut at = 0;
            let mut mismatch = None;
            let objects = allocate_gr_objects(
                role,
                GrPartners {
                    primary: 10,
                    secondary,
                },
                |class, engine| {
                    let actual = Some((class, engine));
                    if expected.get(at).copied() != actual {
                        mismatch = Some((at, expected.get(at).copied(), actual));
                        return None;
                    }
                    at += 1;
                    Some(at as u32)
                },
            );
            if mismatch.is_none() && at != expected.len() {
                mismatch = Some((at, expected.get(at).copied(), None));
            }
            (objects, mismatch)
        };
        let compute = (0xcec0, 0);
        let graphics = [(0xcab5, 10), (0xcd40, 0), (0x902d, 0), (0xce97, 0), compute];
        assert_eq!(check(GrRole::Graphics, 11, &graphics).1, None);
        assert_eq!(check(GrRole::Child, 11, &[(0xcab5, 11), compute]).1, None);
        assert_eq!(check(GrRole::Child, 0, &[compute]).1, None);
        let only_compute = GrObjects {
            compute: 1,
            ..GrObjects::default()
        };
        assert_eq!(
            check(GrRole::Producer, 11, &[compute]),
            (Some(only_compute), None)
        );
        // 2444, sequences 1390/1391. The second request was spurious.
        assert_eq!(
            check(GrRole::Producer, 11, &[compute, (0xce97, 0)]).1,
            Some((1, Some((0xce97, 0)), None))
        );
        assert_eq!(
            check(GrRole::Child, 11, &[compute]).1,
            Some((0, Some(compute), Some((0xcab5, 11))))
        );
        assert_eq!(
            check(GrRole::Producer, 0, &[]).1,
            Some((0, None, Some(compute)))
        );
    }

    #[test]
    fn gr_allocation_stops_on_first_required_failure() {
        for fail in 0..5 {
            let mut calls = 0;
            let result = allocate_gr_objects(
                GrRole::Graphics,
                GrPartners {
                    primary: 10,
                    secondary: 0,
                },
                |_, _| {
                    calls += 1;
                    (calls != fail + 1).then_some(1)
                },
            );
            assert!(result.is_none());
            assert_eq!(calls, fail + 1);
        }
        assert!(
            allocate_gr_objects(GrRole::Producer, GrPartners::default(), |_, _| Some(0)).is_none()
        );
    }

    #[test]
    fn only_orders_without_payload_can_retire_without_a_channel() {
        assert!(!needs_channel(0, 0, &[]));
        assert!(!needs_channel(0, 0, &[0, 0]));
        assert!(needs_channel(0, 1, &[]));
        assert!(needs_channel(1, 0, &[]));
        assert!(needs_channel(0, 0, &[1, 0]));
        assert!(needs_channel(0, 0, &[0, 1]));
    }

    #[test]
    fn user_channel_class_is_independent_of_runqueue_and_notification_flags() {
        for flags in [0u32, 0x1000_0010] {
            for extra in [0, 1 << 5] {
                let (outer, inner) = user_channel_flags(flags | extra);
                assert_eq!(outer, flags);
                assert_eq!(inner & 3, 0);
                assert_eq!(inner, 0x14);
            }
            let (k_outer, k_inner) = kernel_channel_flags(flags);
            assert_eq!(k_outer, flags | (1 << 5));
            assert_eq!(k_inner & 3, 2);
            assert_eq!(k_inner, 0x16);
        }
    }
    #[test]
    fn gr_globals_read_all_engine_slots_and_honor_alignment() {
        let mut props = [0u8; 0xd0];
        for (i, id) in [3, 4, 5, 6, 7, 8, 9, 10].into_iter().enumerate() {
            let start = (0x11 + i) * 8;
            props[start..start + 4].copy_from_slice(&(u32::from(id) * 4096 - 1).to_le_bytes());
            props[start + 4..start + 8].copy_from_slice(&65536u32.to_le_bytes());
            let spec = GrBufferSpec::global(&props, i).unwrap();
            assert_eq!(GR_GLOBAL_IDS[i], id);
            assert_eq!(spec.size, usize::from(id) * 4096);
            assert_eq!(spec.alignment, 65536);
            let length = spec.allocation_size().unwrap();
            assert_eq!(spec.aligned_base(4096, length), Some(65536));
            assert_eq!(spec.aligned_base(4096, length - 1), None);
        }
        assert!(GrBufferSpec::global(&props, 8).is_none());
        assert!(GrBufferSpec::global(&props[..0xbf], 6).is_none());
        props[0xbc..0xc0].copy_from_slice(&0x3000u32.to_le_bytes());
        assert!(GrBufferSpec::global(&props, 6).is_none());
        props[0xb8..0xc0].fill(0);
        assert!(GrBufferSpec::global(&props, 6)
            .unwrap()
            .allocation_size()
            .is_none());
    }

    #[test]
    fn gr_global_initialization_retries_and_independent_binding() {
        let mut b = [0u8; 0x230];
        let dma = |i: usize| (i != 4 && i != 5).then_some(((i as u64 + 1) * 4096, 4096));
        let mut committed = 0;
        for (attempt, expected) in [(0, 4), (1, 4), (2, 2)] {
            let mut p = GrPromotion::new(&mut b, 0, 1, 2).unwrap();
            p.add(0, Some((0x100000, 0x377000)), None).unwrap();
            p.add(2, Some((0x500000, 0x9000)), None).unwrap();
            let pending = p.initialize_globals(committed, dma).unwrap();
            let bytes = p.finish().unwrap();
            assert_eq!(bytes[40], expected);
            assert_eq!(pending, 0xc0);
            if expected == 4 {
                assert_eq!(&bytes[0x8c..0x90], &[9, 0, 1, 1]);
                assert_eq!(&bytes[0xac..0xb0], &[10, 0, 1, 1]);
            }
            if attempt != 0 {
                committed = pending;
            }
        }
        let va = [4096, 8192, 12288, 16384, 0, 0, 0x500000, 0x600000];
        for channel in [2, 3] {
            let mut p = GrPromotion::new(&mut b, 0, 1, channel).unwrap();
            p.add(0, None, Some(0x100000)).unwrap();
            p.add(2, None, Some(0x200000)).unwrap();
            p.bind_globals(committed, &va).unwrap();
            let bytes = p.finish().unwrap();
            assert_eq!(bytes[40], 8);
            assert_eq!(&bytes[0xf8..0x100], &va[6].to_le_bytes());
            assert_eq!(&bytes[0x10c..0x110], &[9, 0, 0, 0]);
            assert_eq!(&bytes[0x12c..0x130], &[10, 0, 0, 0]);
        }
        let mut p = GrPromotion::new(&mut b, 0, 1, 4).unwrap();
        assert!(p.bind_globals(0x80, &va).is_none());
        let mut p = GrPromotion::new(&mut b, 0, 1, 4).unwrap();
        assert_eq!(
            p.initialize_globals(committed, |_| Some((4096, 4096))),
            Some(0xe0)
        );
        assert_eq!(&p.finish().unwrap()[0x4c..0x50], &[8, 0, 1, 1]);
        let mut p = GrPromotion::new(&mut b, 0, 1, 4).unwrap();
        assert_eq!(p.initialize_globals(0, |_| None), Some(0));
        assert!(p.finish().is_none());
    }

    #[test]
    fn registered_queue_preserves_the_descriptor_kind_and_system_aperture() {
        for (reuse, force, flags) in [
            (true, false, 0x08f),
            (true, true, 0x68f),
            (false, false, 0x68f),
            (false, true, 0x68f),
        ] {
            let kind = PagingQueueKind::from_policy(reuse, force);
            for pa in [0, 0x12345000, 1 << 47, (1 << 52) - 4096] {
                assert_eq!(kind.page_entry(pa), Some(pa | flags));
                assert_eq!(kind.page_entry(pa + 1), None);
            }
            assert_eq!(kind.page_entry(1 << 52), None);
        }
    }

    #[test]
    fn gr_context_pages_are_protected_but_queues_remain_user_accessible() {
        assert_eq!(gr_page_entry(0x12345000, false), Some(0x1234568d));
        assert_eq!(gr_page_entry(0x12345000, true), Some(0x12345695));
        assert_eq!(gr_vram_page_entry(0x12345000), Some(0x12345691));
        assert_eq!(gr_page_entry(0x12345001, true), None);
        assert_eq!(gr_vram_page_entry(0x12345001), None);
    }

    #[test]
    fn gr_promotion_compacts_in_resource_order_and_preserves_independent_flags() {
        let mut bytes = [0xa5u8; 0x231];
        let mut p = GrPromotion::new(&mut bytes, 0, 0x1234, 0xabc).unwrap();
        p.add(0, Some((0x11000, 0x377000)), None).unwrap();
        p.add(1, None, None).unwrap();
        p.add(2, Some((0x22000, 0x9000)), Some(0xffe0010000))
            .unwrap();
        p.add(3, None, Some(0xffe0020000)).unwrap();
        let b = p.finish().unwrap();
        assert_eq!(b.len(), 0x230);
        assert_eq!(b[..12], [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(b[12..20], [0x34, 0x12, 0, 0, 0xbc, 0xa, 0, 0]);
        assert!(b[20..40].iter().all(|v| *v == 0));
        assert_eq!(b[40..48], [3, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&b[0x30..0x38], &0x11000u64.to_le_bytes());
        assert_eq!(&b[0x40..0x48], &0x377000u64.to_le_bytes());
        assert_eq!(b[0x48..0x50], [5, 0, 0, 0, 0, 0, 1, 1]);
        assert_eq!(b[0x68..0x70], [5, 0, 0, 0, 2, 0, 1, 0]);
        assert_eq!(&b[0x78..0x80], &0xffe0020000u64.to_le_bytes());
        assert_eq!(b[0x88..0x90], [0, 0, 0, 0, 3, 0, 0, 0]);
        assert!(b[0x90..].iter().all(|v| *v == 0));
        assert_eq!(bytes[0x230], 0xa5);
    }

    #[test]
    fn gr_promotion_checks_targets_order_and_empty_lists() {
        let mut b = [0u8; 0x230];
        assert!(GrPromotion::new(&mut b[..0x22f], 0, 1, 2).is_none());
        assert!(GrPromotion::new(&mut b, 0, 1, 0).is_none());
        assert!(GrPromotion::new(&mut b, 0, 1, 2)
            .unwrap()
            .finish()
            .is_none());
        let mut p = GrPromotion::new(&mut b, 0, 1, 2).unwrap();
        assert!(p.add(0, Some((0, 16)), None).is_none());
        assert!(p.add(0, None, Some(0)).is_none());
        for id in GrPromotion::COMPUTE {
            p.add(id, None, Some(4096)).unwrap();
        }
        assert!(p.add(11, None, Some(4096)).is_none());
        assert!(p.add(2, None, Some(4096)).is_none());
        assert_eq!(p.finish().unwrap()[40], 6);
    }

    #[test]
    fn cpu_aperture_bookkeeping_keeps_both_full_width_inputs() {
        let mut state = WddmState::new();
        let handle = 0xffff_8888_0000_1234;
        let pages = 0x1_0000_0040;
        assert_eq!(state.map_cpu_host_aperture(handle, 17, pages), NvStatus::OK);
        let record = &state.host_aperture_maps[0];
        assert_eq!(record.alloc_handle, handle);
        assert_eq!(record.page_count, pages);
        assert_eq!(state.unmap_cpu_host_aperture(17), NvStatus::OK);
        assert!(!state.host_aperture_maps[0].in_use);
    }

    #[test]
    fn allocation_failure_unwinds_only_published_handles_in_order() {
        for fail_at in 0..4 {
            let mut output = [99u32; 4];
            let mut next = 0;
            let mut released = 0;
            let result = create_allocation_batch(
                &mut next,
                &mut output,
                |index, slot| {
                    if *index == fail_at {
                        return Err(nv_win_abi::NtStatus::NO_MEMORY);
                    }
                    *index += 1;
                    *slot = *index;
                    Ok(*slot)
                },
                |_, slot| {
                    released += 1;
                    assert_eq!(core::mem::take(slot), released);
                },
            );
            assert_eq!(result, Err(nv_win_abi::NtStatus::NO_MEMORY));
            assert_eq!(released, fail_at);
            assert_eq!(next, fail_at);
            assert!(output[..fail_at as usize].iter().all(|&v| v == 0));
            assert!(output[fail_at as usize..].iter().all(|&v| v == 99));
        }
    }

    #[test]
    fn allocation_success_retains_every_handle_and_returns_the_first() {
        let mut output = [0; 3];
        let result = create_allocation_batch(
            &mut 40u32,
            &mut output,
            |next, slot| {
                *next += 1;
                *slot = *next;
                Ok::<_, NvStatus>(*slot)
            },
            |_, _| panic!("released a successful batch"),
        );
        assert_eq!(result, Ok(Some(41)));
        assert_eq!(output, [41, 42, 43]);
    }

    #[test]
    fn fence_lookup_uses_the_requested_node_and_physical_adapter() {
        let completed = [11, 22, 33, 44, 55];
        for (node, value) in completed.iter().enumerate() {
            assert_eq!(completed[scheduler_node(node as u32, 0).unwrap()], *value);
        }
        assert_eq!(scheduler_node(0, 1), None);
        assert_eq!(scheduler_node(SCHEDULER_NODES, 0), None);
        assert_eq!(scheduler_node(u32::MAX, 0), None);
    }

    #[test]
    fn gp_names_and_children_are_scoped_to_live_device_and_affinity() {
        let mut st = WddmState::new();
        let d = st.create_device(0).unwrap();
        let d2 = st.create_device(0).unwrap();
        let parent = GpContext {
            mode: 0,
            index: 15,
            name: 4,
            parent: 0,
        };
        let child = GpContext {
            mode: 3,
            index: 1,
            name: 5,
            parent: 4,
        };
        let a = st.create_context(d, 3, 1).unwrap();
        let b = st.create_context(d2, 3, 1).unwrap();
        let other = st.create_context(d, 3, 2).unwrap();
        for c in [a, b, other] {
            assert!(st.bind_gp(c, parent));
            assert_eq!(st.gp_members(c), 0);
        }
        let one = st.create_context(d, 3, 1).unwrap();
        assert!(st.bind_gp(one, child));
        assert_eq!(st.gp_members(a), 3);
        assert_eq!(st.gp_members(b), 0);
        assert_eq!(st.gp_members(other), 0);
        assert_eq!(st.effective_gp(a, None).unwrap().1.mode, 1);
        assert_eq!(st.effective_gp(a, Some(5)), Some((one, child)));
        assert_eq!(st.effective_gp(a, Some(4)), None);
        let two = st.create_context(d, 3, 1).unwrap();
        assert!(!st.bind_gp(two, child));
        assert!(!st.bind_gp(two, GpContext { index: 0, ..child }));
        assert!(st.bind_gp(
            two,
            GpContext {
                index: 15,
                name: 6,
                ..child
            }
        ));
        assert_eq!(st.gp_members(a), 0x8003);
        assert_eq!(st.destroy_context(one), NvStatus::OK);
        assert_eq!(st.gp_members(a), 0x8001);
        assert_eq!(st.destroy_context(a), NvStatus::OK);
        let new = st.create_context(d, 3, 1).unwrap();
        assert!(st.bind_gp(
            new,
            GpContext {
                mode: 1,
                index: 0,
                ..parent
            }
        ));
        assert_eq!(st.gp_members(new), 1);
        let dup = st.create_context(d, 3, 1).unwrap();
        assert!(st.bind_gp(dup, parent));
        assert_eq!(st.effective_gp(two, Some(4)), None);
    }

    #[test]
    fn gp_observed_owner_pairs_do_not_share_a_child() {
        let mut st = WddmState::new();
        let d = st.create_device(0).unwrap();
        for name in [4, 7, 9] {
            let a = st.create_context(d, 3, 1).unwrap();
            assert!(st.bind_gp(
                a,
                GpContext {
                    mode: 1,
                    index: 0,
                    name,
                    parent: 0
                }
            ));
            let b = st.create_context(d, 3, 1).unwrap();
            assert!(st.bind_gp(
                b,
                GpContext {
                    mode: 3,
                    index: 1,
                    name: name + 1,
                    parent: name
                }
            ));
            assert_eq!(st.gp_members(a), 3);
            assert_eq!(st.gp_members(b), 0);
            assert_eq!(st.effective_gp(a, Some(name + 1)).unwrap().0, b);
        }
    }

    #[test]
    fn standalone_stops_at_first_empty_pair_and_does_not_use_slot_hint() {
        let mut p = [0; 0x130];
        p[0x15] = 15;
        p[0x38] = 1;
        assert_eq!(ordinary_members(&p), 0);
        for i in 0..31 {
            p[0x30 + 8 * i] = 1;
        }
        assert_eq!(ordinary_members(&p), 0xffff_fffe);
        p[0x40] = 0;
        assert_eq!(ordinary_members(&p), 6);
    }

    #[test]
    fn context_validation_and_mode_are_separate_from_descriptor_count() {
        let mut ctx = [0u8; 0xdf5];
        ctx[0..4].copy_from_slice(&0x4e564441u32.to_le_bytes());
        ctx[6] = 1;
        ctx[8..12].copy_from_slice(&0xdf5u32.to_le_bytes());
        ctx[12] = 1;
        ctx[0x14] = 0x40;
        ctx[0x15] = 0xab;
        ctx[0x20] = 0x17;
        ctx[0xd54] = 0x30;
        for kind in 0..=11 {
            ctx[16] = kind;
            assert_eq!(
                GpContext::decode(&ctx).is_some(),
                matches!(kind, 2..=8 | 10)
            );
        }
        ctx[16] = 2;
        assert_eq!(
            GpContext::decode(&ctx),
            Some(GpContext {
                mode: 2,
                index: 11,
                name: 0x17,
                parent: 0x30
            })
        );
        assert_eq!(GpContext::decode(&ctx[..0xdf4]), None);
        for i in [0, 6, 8, 12] {
            ctx[i] ^= 1;
            assert_eq!(GpContext::decode(&ctx), None);
            ctx[i] ^= 1;
        }
        let mut wire = [0u8; 0x354];
        wire[0x170] = 7;
        let mut out = [0; GP_PREFIX_CAPACITY];
        for mode in 0..=4 {
            ctx[0x14] = mode << 5;
            let indexed = GpContext::decode(&ctx).unwrap().indexed();
            assert_eq!(
                decode_gp_prefix(&wire, indexed, &mut out),
                Some(usize::from(matches!(mode, 1 | 2)))
            );
        }
        assert_eq!(out[0], 7);
        wire[0x274] = 2;
        assert_eq!(decode_gp_prefix(&wire, false, &mut out), Some(0));
        wire[0x28] = 2;
        assert_eq!(decode_gp_prefix(&wire, false, &mut out), Some(1));
    }

    #[test]
    fn reservations_are_per_lane_and_independent_of_os_fence_gaps() {
        let mut seq = [0; GP_LANES];
        let lane = gp_lane(2, 3).unwrap();
        assert_eq!(lane, 19);
        for (fence, expected) in [(17, 1), (17, 2), (2000, 3), (0, 4)] {
            let actual = reserve_gp_sequence(&mut seq, lane).unwrap();
            assert_eq!(actual, expected);
            assert_ne!(actual, fence);
        }
        assert_eq!(
            reserve_gp_sequence(&mut seq, gp_lane(2, 0).unwrap()),
            Some(1)
        );
        assert_eq!(
            reserve_gp_sequence(&mut seq, gp_lane(3, 3).unwrap()),
            Some(1)
        );
        seq[lane] = u32::MAX;
        assert_eq!(reserve_gp_sequence(&mut seq, lane), Some(0));
        assert_eq!(gp_lane(0, 8), None);
        assert_eq!(gp_lane(SCHEDULER_NODES, 0), None);
        assert_eq!(reserve_gp_sequence(&mut seq, GP_LANES), None);
        assert_ne!(gp_identity(3, 4), gp_identity(4, 4));
        assert_ne!(gp_identity(3, 4), gp_identity(3, 5));
        assert_eq!(gp_identity(0, 4), 0);
        assert_eq!(gp_identity(4, 0), 0);
    }

    #[test]
    fn reserved_queue_records_cannot_be_reused_by_commands() {
        let mut last = GP_HEADER_BYTES;
        for n in 0..GP_RECORDS as u32 {
            let off = gp_completion_offset(n);
            assert!(off >= last);
            assert_eq!(gp_sync_offset(n), off + 64);
            last = off + 96;
        }
        assert!(last <= 0xff00);
        assert_eq!(gp_completion_offset(GP_RECORDS as u32), GP_HEADER_BYTES);
        assert!(!gp_slot_retired(88, 87));
        assert!(gp_slot_retired(88, 88));
        assert!(gp_slot_retired(u32::MAX, 0));
        assert!(!gp_slot_retired(1, u32::MAX));
    }
    #[test]
    fn gp_reservation_leaves_one_free_across_wrap_and_uses_the_pre_append_put() {
        for cap in 1..17 {
            for get in 0..cap {
                for put in 0..cap {
                    let free = cap - ((cap + put - get) % cap);
                    for n in 0..=cap {
                        assert_eq!(gp_fits(cap, put, get, n), n < free);
                    }
                }
            }
        }
        assert!(!gp_fits(8, 8, 0, 1));
        assert!(!gp_fits(8, 2, 8, 1));
        assert!(gp_fits(8, 3, u32::MAX, 7));
        assert!(!gp_fits(8, 3, u32::MAX, 8));
        assert_eq!(
            gp_progress(0x11_ffff_ffc0, 4095),
            [0x2005_0017, 0, 0x12, 4095, 0, 1]
        );
    }

    #[test]
    fn producer_never_aliases_an_indexed_or_main_stream() {
        assert_eq!(descriptor_route(0), Some(GpRoute::Main));
        for i in 1..GP_CHANNELS {
            assert_eq!(descriptor_route(i), Some(GpRoute::Auxiliary(i - 1)));
            assert_ne!(i - 1, GP_PRODUCER);
        }
        assert_eq!(descriptor_route(GP_CHANNELS), None);
        for n in 0..=GP_PREFIX_CAPACITY {
            let entries = [1; GP_PREFIX_CAPACITY];
            assert_eq!(
                split_gp_prefix(&entries[..n], true),
                (&entries[..n], &entries[..0])
            );
            assert_eq!(
                split_gp_prefix(&entries[..n], false),
                (&entries[..0], &entries[..n])
            );
        }
    }

    #[test]
    fn producer_signals_every_time_and_consumers_acquire_on_identity_change() {
        let address = 0xab_1357_0000;
        let first = GpSync::producer(address, 0xffffffff, 0, 55).unwrap();
        assert_eq!(
            first.words(false),
            [0x2005_0017, 0x13570020, 0xab, u32::MAX, 0, 0x1001]
        );
        assert!(first.acquire);
        assert_eq!(first.words(true)[5], 0x1003);
        let next = GpSync::producer(address, 0, 55, 55).unwrap();
        assert!(!next.acquire);
        assert_eq!(next.words(false)[3], 0);
        assert!(GpSync::producer(address, 1, 55, 56).unwrap().acquire);
        assert_eq!(GpSync::producer(0, 1, 55, 56), None);
        assert_eq!(GpSync::producer(address, 1, 55, 0), None);
        assert_eq!(GpSync::producer(u64::MAX, 1, 55, 56), None);
    }

    #[test]
    fn indexed_prefix_zero_is_an_inclusive_bound() {
        let mut p = [0; 0x354];
        let mut out = [0; GP_PREFIX_CAPACITY];
        // Same shape as the captured fresh two-channel packet. Only
        // channel one has a range. The independent scalar flag is clear.
        let entry = 0x6200_ed71_3000u64;
        p[0x170..0x178].copy_from_slice(&entry.to_le_bytes());
        p[0x274] = 2;
        p[0x284] = 3;
        p[0x28a] = 2;
        p[0x178] = 0xff;
        assert_eq!(decode_gp_prefix(&p, true, &mut out), Some(1));
        assert_eq!(out[..2], [entry, 0]);
        p[0x28] = 2;
        assert_eq!(decode_gp_prefix(&p, true, &mut out), Some(1));
        p[0x270] = 1;
        assert_eq!(decode_gp_prefix(&p, true, &mut out), Some(2));
        assert_eq!(out[..2], [entry, 0xff]);
    }

    #[test]
    fn indexed_prefix_preserves_every_legal_last_index() {
        let mut p = [0; 0x354];
        p[0x274] = 16;
        for i in 0..GP_PREFIX_CAPACITY {
            p[0x170 + 8 * i] = (i + 1) as u8;
        }
        for last in 0..GP_PREFIX_CAPACITY {
            let mut out = [0; GP_PREFIX_CAPACITY];
            p[0x270] = last as u8;
            assert_eq!(decode_gp_prefix(&p, true, &mut out), Some(last + 1));
            for (i, value) in out.into_iter().enumerate() {
                assert_eq!(value, if i <= last { i as u64 + 1 } else { 0 });
            }
        }
    }

    #[test]
    fn prefix_is_atomic_on_bad_ranges_and_never_consumes_metadata() {
        let mut p = [0; 0x354];
        let mut out = [9; GP_PREFIX_CAPACITY];
        p[0x274] = 1;
        assert_eq!(decode_gp_prefix(&p, true, &mut out), Some(0));
        p[0x170] = 1;
        assert_eq!(decode_gp_prefix(&p[..0x283], true, &mut out), None);
        p[0x270] = 2;
        p[0x180] = 3;
        assert_eq!(decode_gp_prefix(&p, true, &mut out), None);
        p[0x178] = 2;
        p[0x270] = 32;
        assert_eq!(decode_gp_prefix(&p, true, &mut out), None);
        p[0x270] = 0;
        p[0x274] = 17;
        assert_eq!(decode_gp_prefix(&p, true, &mut out), None);
        assert_eq!(out, [9; GP_PREFIX_CAPACITY]);
    }

    #[test]
    fn scalar_prefix_is_independent_of_indexed_counts() {
        let mut p = [0; 0x178];
        let mut out = [0; GP_PREFIX_CAPACITY];
        p[0x170] = 9;
        assert_eq!(decode_gp_prefix(&p, false, &mut out), Some(0));
        p[0x28] = 2;
        assert_eq!(decode_gp_prefix(&p, false, &mut out), Some(1));
        assert_eq!(out[0], 9);
    }

    #[test]
    fn inline_gp_never_reads_stale_tail_to_fill_holes() {
        let mut src = [0u8; 32];
        src[0] = 1;
        src[16] = 3;
        src[24] = 0xff;
        let mut out = [0; INLINE_GP_CAPACITY];
        assert_eq!(decode_inline_gp(&src, Some(0), &mut out), 0);
        assert_eq!(decode_inline_gp(&src, Some(3), &mut out), 2);
        assert_eq!(out[..2], [1, 3]);
        assert_eq!(decode_inline_gp(&src[..23], Some(3), &mut out), 1);
        assert_eq!(decode_inline_gp(&src, None, &mut out), 3);
    }

    #[test]
    fn inline_gp_retains_the_second_half_of_a_full_packet() {
        let mut src = [0u8; INLINE_GP_CAPACITY * 8];
        for (i, entry) in src.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            entry.copy_from_slice(&(i as u64 + 1).to_le_bytes());
        }
        let mut out = [0; INLINE_GP_CAPACITY];
        for count in [32, 33, 64] {
            assert_eq!(
                decode_inline_gp(&src, Some(count), &mut out),
                count as usize
            );
            assert_eq!(out[count as usize - 1], count as u64);
        }
    }

    #[test]
    fn history_precision_requires_all_nodes_and_preserves_the_tail() {
        let mut out = [7; SCHEDULER_NODES as usize + 1];
        let count = SCHEDULER_NODES as usize;
        assert_eq!(history_precision(&mut out[..count - 1]), None);
        assert_eq!(out, [7; SCHEDULER_NODES as usize + 1]);
        assert_eq!(history_precision(&mut out), Some(()));
        assert_eq!(&out[..count], &[64; SCHEDULER_NODES as usize]);
        assert_eq!(out[count], 7);
    }

    #[test]
    fn history_packed_continues_in_source_bytes() {
        let mut source = [0u8; 44];
        source[4] = 3;
        source[8] = 4;
        source[20..28].fill(1);
        source[28..36].fill(2);
        source[36..].fill(3);
        let mut out = [0xa5; 17];
        assert_eq!(format_history(&source, &mut out, 0), Some((2, 16)));
        assert_eq!(out[..8], [1; 8]);
        assert_eq!(out[8..16], [2; 8]);
        assert_eq!(out[16], 0xa5);
        assert_eq!(format_history(&source, &mut out, 16), Some((1, 0)));
        assert_eq!(out[..8], [3; 8]);
        assert_eq!(out[8..16], [2; 8]);
    }

    #[test]
    fn history_pairs_skip_at_most_sixteen_and_select_the_second_qword() {
        let mut source = [0u8; 72];
        source[4] = 2;
        source[8] = 8;
        source[16..20].fill(0xff);
        source[20] = 3;
        source[48..56].fill(5);
        source[64..72].fill(6);
        let mut out = [0; 8];
        assert_eq!(format_history(&source, &mut out, 0), Some((1, 16)));
        assert_eq!(out, [5; 8]);
        assert_eq!(format_history(&source, &mut out, 16), Some((1, 0)));
        assert_eq!(out, [6; 8]);
        source[20] = 2;
        assert_eq!(format_history(&source, &mut out, 0), Some((1, 8)));
        assert_eq!(out, [0; 8]);
    }

    #[test]
    fn malformed_history_cannot_overrun_or_publish_a_prefix() {
        let mut out = [0xa5; 8];
        let mut source = [0; 32];
        assert_eq!(format_history(&source, &mut out, 0), Some((0, 0)));
        source[4] = 2;
        for length in 0..source.len() {
            assert_eq!(format_history(&source[..length], &mut out, 0), None);
        }
        for offset in [1, 7, 24, u32::MAX] {
            assert_eq!(format_history(&source, &mut out, offset), None);
        }
        assert_eq!(format_history(&source, &mut out[..7], 0), None);
        source[8] = 8;
        source[20] = 1;
        assert_eq!(format_history(&source, &mut out, 0), None);
        source[8..12].fill(0xff);
        assert_eq!(format_history(&source, &mut out, 0), None);
        source[8..12].fill(0);
        source[4..8].fill(0xff);
        assert_eq!(format_history(&source, &mut out, 0), None);
        assert_eq!(out, [0xa5; 8]);
    }

    #[test]
    fn history_buffer_is_independent_of_segment_and_visibility() {
        let history = 1u64 << 59;
        for (preference, usage, expected) in [
            (1, 0, 0x4001),       // local
            (2, 0, 0x4001),       // aperture
            (0x40, 0, 0x4005),    // cached
            (0x41, 0, 0x4005),    // mixed with host access disabled
            (1, 0x40000, 0x4000), // usage restricts CPU visibility
            (1, 0x200000, 0x4000),
        ] {
            let policy = simple_policy(history | 0x800, usage, preference);
            assert_eq!(policy.flags, expected);
        }
        assert_eq!(simple_policy(history | 0x0100_0000, 0, 2).flags, 0x4011);
        assert_eq!(simple_policy(history, 0, 2).flags, 0x4001);
        for bit in 0..64 {
            let flags = simple_policy(1u64 << bit, 0, 2).flags;
            assert_eq!(flags & 0x4000 != 0, bit == 59);
        }
    }

    #[test]
    fn standard_primary_is_local_even_with_attribute_bit_eleven() {
        let surface = standard_surface(1, 1920, 1080, 32).unwrap();
        assert_eq!(surface.pitch, 7680);
        assert_eq!(surface.attributes, 0x80a);
        let primary = simple_policy(surface.attributes, surface.usage, surface.segments);
        assert_eq!((primary.placement.read, primary.flags), (2, 0));
        assert_eq!(simple_policy(0x800, 0x240000, 0x41).flags, 0);
        assert_eq!(simple_policy(0x800, 0x81008000, 0x40).placement.read, 1);
        assert_eq!(simple_policy(0x800, 0, 1).placement.preferred, 2);
    }

    #[test]
    fn staging_and_shadow_have_output_pitch_and_separate_storage_rules() {
        let stage = standard_surface(3, 33, 9, 32).unwrap();
        let shadow = standard_surface(2, 33, 9, 16).unwrap();
        assert_eq!((stage.pitch, stage.rows), (256, 9));
        assert_eq!((shadow.pitch, shadow.rows), (128, 16));
        for surface in [stage, shadow] {
            let policy = simple_policy(surface.attributes, surface.usage, surface.segments);
            assert_eq!((policy.placement.read, policy.flags), (1, 5));
        }
        assert!(standard_surface(3, u32::MAX, 1080, 32).is_none());
        assert!(standard_surface(2, 10, u32::MAX, 32).is_none());
        assert!(standard_surface(6, 1, 1, 32).is_none());
    }

    #[test]
    fn preemption_requires_a_drained_node() {
        assert!(preempt_ready(0, 0, false));
        assert!(!preempt_ready(0xd48, 0xd46, false));
        assert!(!preempt_ready(0xd48, 0xd48, true));
        assert!(preempt_ready(0xd48, 0xd48, false));
        assert!(!preempt_ready(0, u32::MAX, false));
    }

    #[test]
    fn wddm_device_alloc_context_paging_submit_interrupt_lifecycle() {
        let mut st = WddmState::new();
        let dev = st.create_device(0).unwrap();
        let alloc = st
            .create_allocation(&WddmAllocationDesc {
                device_handle: dev,
                size: 0x1_2345,
                alignment: 0x10000,
                prefer_vram: true,
                width: 1920,
                height: 1080,
                pitch: 7680,
                format: 21,
            })
            .unwrap();
        assert_eq!(alloc.size, 0x2_0000);
        assert_eq!(alloc.segment_id, 2);
        assert_eq!(WDDM_SEGMENT_APERTURE, 1);
        let refs = allocation::References::construction();
        assert!(refs.retain()); // adapter
        assert!(refs.retain()); // open

        let ctx = st.create_context(dev, 0, 1).unwrap();
        st.record_paging_op();
        assert_eq!(st.submit_command(ctx, 42, false), NvStatus::OK);
        assert_eq!(st.submit_command(ctx, 43, true), NvStatus::OK);
        assert_eq!(st.preempt_command(44), NvStatus::OK);
        assert_eq!(st.commands_submitted, 1);
        assert_eq!(st.virtual_commands_submitted, 1);
        assert_eq!(st.preemptions, 1);
        assert_eq!(st.last_completed_fence, 0);
        st.enqueue_pending_fence(PendingFenceInterrupt {
            valid: true,
            node_ordinal: 0,
            fence_id: 42,
            monitored_value: 0,
            is_hw_queue: false,
        });
        assert_eq!(st.take_pending_interrupt().unwrap().fence_id, 42);
        assert_eq!(st.submit_command(ctx, 45, true), NvStatus::OK);
        assert_eq!(st.preempt_command(46), NvStatus::OK);
        assert_eq!(st.last_completed_fence, 42);

        assert_eq!(st.control_interrupt(1, true), NvStatus::OK);
        assert_eq!(st.interrupt_mask, 1 << 1);
        assert_eq!(st.control_interrupt(33, false), NvStatus::INVALID_ARGUMENT);
        assert_eq!(st.interrupt_mask, 1 << 1);
        assert_eq!(st.control_interrupt(1, false), NvStatus::OK);
        assert_eq!(st.interrupt_mask, 0);

        assert_eq!(st.set_power_state(4), NvStatus::OK); // D3
        assert_eq!(st.set_power_state(1), NvStatus::OK); // D0
        assert_eq!(st.set_power_state(9), NvStatus::INVALID_ARGUMENT);

        assert_eq!(st.destroy_context(ctx), NvStatus::OK);
        assert!(!refs.release()); // unregister
        assert!(!refs.release()); // destroy leaves the open reference
        assert_eq!(refs.count(), 1);
        assert!(refs.release());
        assert!(!refs.retain());
        assert_eq!(st.destroy_device(dev), NvStatus::OK);
        assert_eq!(refs.count(), 0);
    }

    #[test]
    fn wave9_end_to_end_vaspace_gmmu_v3_paging_gpfifo_isr_dpc_and_tdr() {
        use crate::fifo::NV_USERMODE_NOTIFY_CHANNEL_PENDING;
        use crate::mmu::{decode_pte, NV_PFB_PRI_MMU_INVALIDATE, NV_PFB_PRI_MMU_INVALIDATE_PDB};

        struct MockBar0 {
            tlb_pdb: u32,
            tlb_inv: u32,
            doorbell: u32,
        }
        impl MmioAccess for MockBar0 {
            fn read32(&self, _offset: u32) -> u32 {
                0
            }
            fn write32(&mut self, offset: u32, value: u32) {
                match offset {
                    NV_PFB_PRI_MMU_INVALIDATE_PDB => self.tlb_pdb = value,
                    NV_PFB_PRI_MMU_INVALIDATE => self.tlb_inv = value,
                    NV_USERMODE_NOTIFY_CHANNEL_PENDING => self.doorbell = value,
                    _ => {}
                }
            }
        }

        let mut bar0 = MockBar0 {
            tlb_pdb: 0,
            tlb_inv: 0,
            doorbell: 0,
        };
        let mut st = WddmState::new();

        // 1. Process VASpace creation & root page table bind (GB202 Blackwell2 -> Ver3 8 KiB PDB)
        assert_eq!(
            WddmState::get_root_page_table_size(ArchFamily::Blackwell2),
            0x2000
        );
        let proc_h = st.create_process(ArchFamily::Blackwell2).unwrap();
        assert_eq!(
            st.set_root_page_table(
                proc_h,
                0x0010_0000,
                Aperture::SystemCoherent,
                Some(&mut bar0)
            ),
            NvStatus::OK
        );
        assert_ne!(bar0.tlb_pdb, 0);
        assert_ne!(bar0.tlb_inv, 0);

        // 2. Device + VRAM allocation + CPU host aperture map/unmap
        let dev = st.create_device(0).unwrap();
        let alloc = st
            .create_allocation(&WddmAllocationDesc {
                device_handle: dev,
                size: 0x4000,
                alignment: 0x1000,
                prefer_vram: true,
                width: 64,
                height: 64,
                pitch: 256,
                format: 21,
            })
            .unwrap();
        assert_eq!(
            st.map_cpu_host_aperture(u64::from(alloc.handle), 0x10, 4),
            NvStatus::OK
        );

        // 3. BuildPagingBuffer(UpdatePageTable) -> GMMU Ver3 PTE programming
        let mut ptes = [0u64; 4];
        let gpu_va = st
            .build_paging_op(
                PAGING_OP_UPDATE_PAGE_TABLE,
                proc_h,
                0x0080_0000,
                4,
                Aperture::Video,
                Some(&mut ptes),
            )
            .unwrap();
        assert_eq!(gpu_va, 0x0000_0001_0000_0000);
        assert_eq!(st.page_table_updates, 1);
        for (i, &bits) in ptes.iter().enumerate() {
            let pte = decode_pte(Architecture::Blackwell, bits, K4).unwrap();
            assert_eq!(pte.address, 0x0080_0000 + (i as u64) * K4);
        }

        // 4. Independent virtual and hardware queue bookkeeping.
        let ctx = st.create_context(dev, 1, 1).unwrap();
        let queue_ctx = st.create_context(dev, 2, 1).unwrap();
        let hwq = st.create_hw_queue(queue_ctx, gpu_va).unwrap();
        assert!(!st.sync_timeline.register_waiter(100, 0xBEEF).unwrap());
        let waiting = st.sync_timeline;
        assert_eq!(st.submit_command(ctx, 77, true), NvStatus::OK);
        assert_eq!(st.sync_timeline, waiting);
        assert_eq!(st.take_pending_interrupt(), None);
        let (lane, _) = st.queue_submission_owner(hwq).unwrap();
        assert_eq!((lane.node, lane.engine), (2, 0));
        st.record_hw_submission(hwq, 100);
        assert_eq!(st.hw_queue_submissions, 1);
        assert_eq!(bar0.doorbell, 0);
        assert_eq!(st.sync_timeline, waiting);
        assert_eq!(st.take_pending_interrupt(), None);
        assert_eq!(st.last_completed_fence, 0);

        // Model two independently observed retirements in this fixture.
        // Neither notification may be produced by submission.
        st.enqueue_pending_fence(PendingFenceInterrupt {
            valid: true,
            node_ordinal: 1,
            fence_id: 77,
            monitored_value: 0,
            is_hw_queue: false,
        });
        st.enqueue_pending_fence(PendingFenceInterrupt {
            valid: true,
            node_ordinal: 2,
            fence_id: 0,
            monitored_value: 100,
            is_hw_queue: true,
        });
        let mut tokens = [0u64; 16];
        assert_eq!(st.sync_timeline.advance(100, &mut tokens), 1);
        assert_eq!(tokens[0], 0xBEEF);

        // 5. ISR/DPC fence delivery
        let ev1 = st.take_pending_interrupt().unwrap();
        assert_eq!(ev1.fence_id, 77);
        let ev2 = st.take_pending_interrupt().unwrap();
        assert!(ev2.is_hw_queue);
        assert_eq!(ev2.monitored_value, 100);
        assert_eq!(ev2.node_ordinal, 2);
        assert_eq!(st.take_pending_interrupt(), None);
        st.record_dpc_completed();
        assert_eq!(st.dpcs_completed, 1);

        // 6. TDR ResetFromTimeout -> RestartFromTimeout
        assert_eq!(st.reset_from_timeout(), NvStatus::OK);
        assert!(st.watchdog.tdr_in_progress);
        assert_eq!(st.take_pending_interrupt(), None);
        assert_eq!(st.restart_from_timeout(), NvStatus::OK);
        assert!(!st.watchdog.tdr_in_progress);

        assert_eq!(st.unmap_cpu_host_aperture(0x10), NvStatus::OK);
        assert_eq!(st.destroy_hw_queue(hwq), NvStatus::OK);
        assert_eq!(st.destroy_process(proc_h), NvStatus::OK);
    }

    #[test]
    fn stable_power_state_matches_p12_payload_ordering_and_partial_failure() {
        let mut st = WddmState::new();
        assert!(!st.stable_power_state);
        assert_eq!(
            WddmState::stable_power_payload(true),
            [4, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            WddmState::stable_power_payload(false),
            [4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        // Enable sets state before issuing and stops on first failure, clearing state.
        let mut seen = [0usize; 3];
        let mut n = 0usize;
        assert!(!st.set_stable_power_state(1, 3, |i, payload| {
            seen[n] = i;
            n += 1;
            assert_eq!(payload, WddmState::stable_power_payload(true));
            i == 0
        }));
        assert_eq!(n, 2);
        assert_eq!(&seen[..2], &[0, 1]);
        assert!(!st.stable_power_state);

        // Successful enable keeps state = true; repeated enable still reissues (no idempotence).
        let mut calls = 0usize;
        assert!(st.set_stable_power_state(1, 2, |_, _| {
            calls += 1;
            true
        }));
        assert!(st.stable_power_state);
        assert_eq!(calls, 2);
        assert!(st.set_stable_power_state(1, 2, |_, _| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 4);

        // Failed disable retains prior state = true and stops on first failure.
        let mut dcalls = 0usize;
        assert!(!st.set_stable_power_state(2, 3, |i, payload| {
            dcalls += 1;
            assert_eq!(payload, WddmState::stable_power_payload(false));
            i == 0
        }));
        assert_eq!(dcalls, 2);
        assert!(st.stable_power_state);

        // Successful disable clears state = false (any raw != 1 disables).
        assert!(st.set_stable_power_state(u32::MAX, 2, |_, payload| {
            assert_eq!(payload, WddmState::stable_power_payload(false));
            true
        }));
        assert!(!st.stable_power_state);
    }

    #[test]
    fn power_transition_matches_p06_p07_gate_uid_and_internal_state_table() {
        let mut st = WddmState::new();
        assert_eq!((st.power_state, st.internal_power_state), (1, 1));
        for bad in [0u32, 5, u32::MAX] {
            assert_eq!(
                st.apply_power_transition(WddmState::DISPLAY_ADAPTER_HW_ID, bad, 0, false),
                Err(0xC000_000D)
            );
        }
        // Sleep/hibernate gate precedes UID handling and applies even for D0.
        assert_eq!(
            st.apply_power_transition(0, 1, 2, true),
            Err(WddmState::STATUS_POWER_SLEEP_GATED)
        );
        assert_eq!(
            st.apply_power_transition(0x100, 1, 3, true),
            Err(WddmState::STATUS_POWER_HIBERNATE_GATED)
        );
        assert_eq!(
            st.apply_power_transition(0, 4, 4, true),
            Ok(PowerTarget::Skip)
        );
        // HardwareUid 0 and child UID never mutate adapter power state.
        assert_eq!(
            st.apply_power_transition(0, 4, 3, false),
            Ok(PowerTarget::Skip)
        );
        assert_eq!(
            st.apply_power_transition(0x1234, 4, 5, false),
            Ok(PowerTarget::Child {
                uid: 0x1234,
                internal_state: 6,
                device_state: 4,
            })
        );
        assert_eq!((st.power_state, st.internal_power_state), (1, 1));
        // Adapter UID maps (D0..D3, action) -> internal state 1..6.
        for (dev, act, expected_internal) in [
            (1u32, 0u32, 1u32),
            (2, 2, 2),
            (3, 3, 3),
            (4, 0, 4),
            (4, 2, 4),
            (4, 3, 5),
            (4, 4, 6),
            (4, 5, 6),
            (4, 6, 6),
            (4, 7, 4),
            (4, 9, 4),
        ] {
            assert_eq!(
                st.apply_power_transition(WddmState::DISPLAY_ADAPTER_HW_ID, dev, act, false),
                Ok(PowerTarget::Adapter {
                    internal_state: expected_internal,
                    device_state: dev,
                    action: act,
                })
            );
            assert_eq!(
                (st.power_state, st.internal_power_state),
                (dev, expected_internal)
            );
        }
    }

    #[test]
    fn power_component_runtime_matches_p16_p17_guards_and_translation() {
        let disabled = PowerComponentRuntime::default();
        assert_eq!(
            disabled.set_f_state(false, 0, 0, |_, _| panic!()),
            PowerComponentRuntime::STATUS_INVALID_PARAMETER
        );
        // Disabled capability translates 0xC000_00BB -> 0xC000_000D.
        assert_eq!(
            disabled.set_f_state(true, 0, 0, |_, _| panic!()),
            PowerComponentRuntime::STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            disabled.control_request(true, Some([1; 16]), |_| panic!()),
            PowerComponentRuntime::STATUS_INVALID_PARAMETER
        );

        let no_mgr = PowerComponentRuntime {
            capability_enabled: true,
            manager_present: false,
            component_count: 2,
        };
        assert_eq!(
            no_mgr.set_f_state(true, 0, 0, |_, _| panic!()),
            PowerComponentRuntime::STATUS_INVALID_PARAMETER
        );
        // P17 missing manager preserves 0xC000_009A unchanged.
        assert_eq!(
            no_mgr.control_request(true, Some([2; 16]), |_| panic!()),
            PowerComponentRuntime::STATUS_INSUFFICIENT_RESOURCES
        );
        assert_eq!(
            no_mgr.control_request(true, None, |_| panic!()),
            PowerComponentRuntime::STATUS_INVALID_PARAMETER
        );

        let enabled = PowerComponentRuntime {
            capability_enabled: true,
            manager_present: true,
            component_count: 2,
        };
        // Component index truncated to u16 (0x0001_0001 -> 1 < 2 succeeds).
        let mut applied = None;
        assert_eq!(
            enabled.set_f_state(true, 0x0001_0001, 1, |idx, f| applied = Some((idx, f))),
            0
        );
        assert_eq!(applied, Some((1, 1)));
        // Signed F-state >= 2 rejected; negative signed passes (< 2).
        assert_eq!(
            enabled.set_f_state(true, 0, 2, |_, _| panic!()),
            PowerComponentRuntime::STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            enabled.set_f_state(true, 0, u32::MAX, |idx, f| applied = Some((idx, f))),
            0
        );
        assert_eq!(applied, Some((0, u32::MAX)));
        assert_eq!(
            enabled.set_f_state(true, 2, 0, |_, _| panic!()),
            PowerComponentRuntime::STATUS_INVALID_PARAMETER
        );
        let mut seen_guid = None;
        assert_eq!(
            enabled.control_request(true, Some([0xaa; 16]), |g| seen_guid = Some(g)),
            0
        );
        assert_eq!(seen_guid, Some([0xaa; 16]));
    }

    #[test]
    fn power_source_propagation_matches_p13_gating_payload_and_continuation() {
        assert_eq!(PowerSourcePropagation::rm_payload(true), 0u32.to_le_bytes());
        assert_eq!(
            PowerSourcePropagation::rm_payload(false),
            1u32.to_le_bytes()
        );
        // flag_3b6c_bit3 or any nonzero query status (including positive) skips all work.
        for (gated, status) in [(true, 0), (false, -1), (false, 1)] {
            let p = PowerSourcePropagation {
                flag_3b6c_bit3: gated,
                target_count: 3,
            };
            assert_eq!(p.run(status, true, |_| panic!(), |_, _| panic!()), 0);
        }
        // Continues across per-target RM failures without retry or rollback.
        let mut mgr = None;
        let mut seen = [false; 3];
        let count = PowerSourcePropagation {
            flag_3b6c_bit3: false,
            target_count: 3,
        }
        .run(
            0,
            false,
            |ac| mgr = Some(ac),
            |i, payload| {
                seen[i] = true;
                assert_eq!(payload, 1u32.to_le_bytes());
                i != 1 // fail target 1, must still visit target 2
            },
        );
        assert_eq!(mgr, Some(false));
        assert_eq!(seen, [true, true, true]);
        assert_eq!(count, 3);
    }

    #[test]
    fn adapter_power_machine_matches_p08_p09_commit_ordering_and_bit3_latch() {
        let mut m = AdapterPowerMachine::new();
        m.selectors = [0x12, 0x13, 0x14, 0x15, 0x16];
        // Invalid internal states return 0x57 with no mutation or steps.
        for bad in [0u32, 7, u32::MAX] {
            assert_eq!(
                m.transition(bad, 0, false, false, |_, _| panic!()),
                Err(0x57)
            );
        }
        // P08 D0: EnableLower runs when bit3 is clear; bit3 latches even on failure;
        // state commits BEFORE notifications.
        m.current_state = 4;
        m.flag_250 = true;
        m.phase_254 = 0;
        let mut d0_steps: [Option<(PowerTransitionStep, u32, u32, bool)>; 8] = [None; 8];
        let mut d0_count = 0usize;
        m.transition(1, 5, false, false, |step, cur| {
            d0_steps[d0_count] = Some((
                step,
                cur.current_state,
                cur.previous_state,
                cur.power_active_bit3,
            ));
            d0_count += 1;
            false // simulate EnableLower failure
        })
        .unwrap();
        assert!(m.power_active_bit3);
        assert_eq!(m.current_state, 1);
        assert_eq!(m.previous_state, 4);
        assert!(!m.flag_250);
        assert_eq!(m.phase_254, 1);
        assert_eq!(d0_count, 4);
        assert_eq!(
            d0_steps[0],
            Some((PowerTransitionStep::EnableLower, 4, 1, false))
        );
        assert_eq!(
            d0_steps[1],
            Some((
                PowerTransitionStep::NotifyManager {
                    new_state: 1,
                    action: 5
                },
                1,
                4,
                true
            ))
        );
        // Second D0 skips EnableLower because bit3 is already set.
        let mut enable_again = false;
        m.transition(1, 0, false, false, |step, _| {
            if step == PowerTransitionStep::EnableLower {
                enable_again = true;
            }
            true
        })
        .unwrap();
        assert!(!enable_again);

        // P08 early restore: invokes EarlyRestore and leaves state unchanged.
        m.current_state = 4;
        let mut early = false;
        m.transition(1, 0, true, false, |step, _| {
            assert_eq!(step, PowerTransitionStep::EarlyRestore);
            early = true;
            true
        })
        .unwrap();
        assert!(early);
        assert_eq!(m.current_state, 4);

        // P09 D3 (state 4): commits BEFORE LowerOp; override_400 forces 0x400; clears bit3.
        m.current_state = 1;
        m.power_active_bit3 = true;
        let mut lower_seen = None;
        m.transition(4, 2, false, true, |step, cur| {
            if let PowerTransitionStep::LowerOp { code, state } = step {
                lower_seen = Some((
                    code,
                    state,
                    cur.current_state,
                    cur.previous_state,
                    cur.power_active_bit3,
                ));
            }
            false // dispatcher still succeeds
        })
        .unwrap();
        assert_eq!(lower_seen, Some((0x400, 4, 4, 1, false)));

        // P09 Shutdown (state 6): commits AFTER LowerOp and skips NotifyManager.
        m.current_state = 1;
        m.power_active_bit3 = true;
        let mut shut_lower = None;
        let mut saw_mgr = false;
        m.transition(6, 4, false, false, |step, cur| {
            if matches!(step, PowerTransitionStep::NotifyManager { .. }) {
                saw_mgr = true;
            }
            if let PowerTransitionStep::LowerOp { code, state } = step {
                shut_lower = Some((code, state, cur.current_state, cur.power_active_bit3));
            }
            false
        })
        .unwrap();
        assert!(!saw_mgr);
        assert_eq!(shut_lower, Some((0x16, 6, 1, false))); // saw pre-commit state 1
        assert_eq!(m.current_state, 6);
        assert_eq!(m.previous_state, 1);
    }
}
