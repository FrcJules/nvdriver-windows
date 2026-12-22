//! Private, contiguous mappings under the execution manager lock.
//! The delegated transport does not provide the local extent retirement
//! result (621.01 140664766, 140665230). Keep mapped DMA until its
//! directory is released, even when channel rollback succeeds first.
use super::{
    encode_dual_pde0_v3, fence, gr_page_entry, gr_vram_page_entry, Aperture, DmaAllocation,
    ExAllocatePool2, ExFreePoolWithTag, HwChannel, HwVaSpace, Ordering, AUX_VA_COUNT,
    DEFAULT_DMA_MAX_PHYS, GR0_SIBLING_COUNT, K4, KMD_GR_VA_BASE, KMD_SIB_SLOT_STRIDE,
    KMD_SIB_VA_BASE, KMD_WINDOW_END, KMD_ZCULL_VA_BASE, KMD_ZCULL_VA_END, NVWIN_POOL_TAG,
    POOL_FLAG_NON_PAGED,
};
use core::{ptr, ptr::NonNull};

// One reservation per primary VA slot, allocated before the first PTE.
// No allocation is allowed to fail at the point of ownership transfer.
struct Backing {
    queue: [Option<DmaAllocation>; 3],
    context: [Option<DmaAllocation>; 2],
    members: [[Option<DmaAllocation>; 3]; GR0_SIBLING_COUNT],
}

// HwExecManager is zero-initialized. Keep None as the null pointer.
#[repr(transparent)]
pub(super) struct Reservation(NonNull<Backing>);

impl Reservation {
    #[inline(never)]
    pub(super) fn new() -> Option<Self> {
        // Allocate off the kernel stack. Initialize each Option in place
        // without relying on a specific representation of None.
        let raw =
            unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, size_of::<Backing>(), NVWIN_POOL_TAG) };
        let ptr = NonNull::new(raw.cast::<Backing>())?;
        unsafe {
            let p = ptr.as_ptr();
            ptr::addr_of_mut!((*p).queue).write([const { None }; 3]);
            ptr::addr_of_mut!((*p).context).write([None, None]);
            let members = ptr::addr_of_mut!((*p).members).cast::<[Option<DmaAllocation>; 3]>();
            for i in 0..GR0_SIBLING_COUNT {
                members.add(i).write([const { None }; 3]);
            }
        }
        Some(Self(ptr))
    }

    #[inline(never)]
    pub(super) fn retain(&mut self, ch: &mut HwChannel) {
        // Only the channel that reserved this slot can reach it. No
        // subsequent channel can claim the slot in the same directory.
        let b = unsafe { self.0.as_mut() };
        b.queue[0] = ch.gpfifo_dma.take();
        b.queue[1] = ch.fence_pb_dma.take();
        b.queue[2] = ch.sem_dma.take();
        b.context[0] = ch.main_ctx_dma.take();
        b.context[1] = ch.patch_ctx_dma.take();
        for (dst, src) in b.members.iter_mut().zip(&mut ch.siblings) {
            dst[0] = src.gpfifo_dma.take();
            dst[1] = src.fence_pb_dma.take();
            dst[2] = src.sem_dma.take();
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        unsafe {
            ptr::drop_in_place(self.0.as_ptr());
            ExFreePoolWithTag(self.0.as_ptr().cast(), NVWIN_POOL_TAG);
        }
    }
}

/// A single contiguous, page-aligned extent. All address and encoding
/// checks precede publication. A span never crosses a protection boundary.
pub(super) struct Span {
    start: u64,
    end: u64,
    first: u64,
}

impl Span {
    pub(super) fn dma(start: u64, dma: &DmaAllocation) -> Option<Self> {
        Self::new(start, dma.phys_addr(), dma.size())
    }

    pub(super) fn vram(start: u64, phys: u64, bytes: usize) -> Option<Self> {
        let len = bytes as u64;
        let end = start.checked_add(len)?;
        if len == 0
            || (start | len) & (K4 - 1) != 0
            || phys == 0
            || start < KMD_GR_VA_BASE
            || (end > KMD_SIB_VA_BASE && !(start >= KMD_ZCULL_VA_BASE && end <= KMD_ZCULL_VA_END))
        {
            return None;
        }
        let first = gr_vram_page_entry(phys)?;
        let last = len - K4;
        if first.checked_add(last)? != gr_vram_page_entry(phys.checked_add(last)?)? {
            return None;
        }
        Some(Self { start, end, first })
    }

    pub(super) fn new(start: u64, phys: u64, bytes: usize) -> Option<Self> {
        let len = bytes as u64;
        let end = start.checked_add(len)?;
        if len == 0
            || (start | len) & (K4 - 1) != 0
            || phys == 0
            || start < KMD_GR_VA_BASE
            || end > KMD_WINDOW_END
            || start < KMD_SIB_VA_BASE && end > KMD_SIB_VA_BASE
        {
            return None;
        }
        // ZCull images are context pages in their own window. A span may
        // not straddle either edge of it.
        let zcull = start >= KMD_ZCULL_VA_BASE && end <= KMD_ZCULL_VA_END;
        if !zcull && start < KMD_ZCULL_VA_END && end > KMD_ZCULL_VA_BASE {
            return None;
        }
        let context = start < KMD_SIB_VA_BASE || zcull;
        let first = gr_page_entry(phys, context)?;
        let last = len - K4;
        // Ver3 encodes the page address in bits 51:12. Only those bits
        // change within the checked run.
        if first.checked_add(last)? != gr_page_entry(phys.checked_add(last)?, context)? {
            return None;
        }
        Some(Self { start, end, first })
    }
}

/// Verify both halves before populating a leaf or claiming its parent.
/// A missing software page is only free when the directory still has
/// the invalid pair written by get_or_create_vaspace.
pub(super) fn check_parent(
    pd: &DmaAllocation,
    slot: usize,
    table: Option<&DmaAllocation>,
) -> Option<()> {
    if slot >= pd.size() / 16 {
        return None;
    }
    let expected = encode_dual_pde0_v3(
        None,
        table.map(|t| (t.phys_addr(), Aperture::SystemCoherent, true)),
    )
    .ok()?;
    let actual = unsafe {
        let p = pd.as_ptr().cast::<u64>().add(2 * slot);
        [p.read_volatile(), p.add(1).read_volatile()]
    };
    (actual == expected).then_some(())
}

impl HwVaSpace {
    pub(super) fn next_auxiliary(&self) -> Option<(usize, u64)> {
        for (i, &word) in self.auxiliary.iter().enumerate() {
            if word != u64::MAX {
                let slot = i * 64 + word.trailing_ones() as usize;
                return (slot < AUX_VA_COUNT)
                    .then_some((slot, KMD_SIB_VA_BASE + slot as u64 * KMD_SIB_SLOT_STRIDE));
            }
        }
        None
    }

    /// Prepare empty, directory-owned leaf tables. Leaving an empty
    /// table on a later error is safe. It contains no borrowed pages.
    #[inline(never)]
    unsafe fn prepare_table(&mut self, slot: usize) -> Option<()> {
        let table = self.kmd_gr_pts.get_mut(slot)?;
        let pd = self.kmd_pd0_dma.as_mut()?;
        check_parent(pd, slot, table.as_ref())?;
        if let Some(page) = table {
            return (page.size() >= K4 as usize).then_some(());
        }
        let page = unsafe { DmaAllocation::alloc_coherent(K4 as usize, DEFAULT_DMA_MAX_PHYS)? };
        let [lo, hi] = encode_dual_pde0_v3(
            None,
            Some((page.phys_addr(), Aperture::SystemCoherent, true)),
        )
        .ok()?;
        *table = Some(page);
        fence(Ordering::SeqCst);
        unsafe {
            let dst = pd.as_mut_ptr().cast::<u64>().add(2 * slot);
            dst.write_volatile(lo);
            dst.add(1).write_volatile(hi);
        }
        Some(())
    }

    /// Caller holds the execution lock and keeps all DMA owners alive
    /// after successful publication. Validate every destination in the
    /// group before writing the first entry, including across tables.
    #[inline(never)]
    pub(super) unsafe fn map_private(&mut self, spans: &[Span]) -> Option<()> {
        for (i, span) in spans.iter().enumerate() {
            if spans[..i]
                .iter()
                .any(|other| other.start < span.end && span.start < other.end)
            {
                return None;
            }
            let mut va = span.start;
            while va < span.end {
                let slot = ((va - KMD_GR_VA_BASE) >> 21) as usize;
                unsafe { self.prepare_table(slot)? };
                let table = self.kmd_gr_pts[slot].as_ref()?;
                let end = span.end.min((va | 0x1f_ffff) + 1);
                while va < end {
                    let idx = ((va >> 12) & 511) as usize;
                    if unsafe { table.as_ptr().cast::<u64>().add(idx).read_volatile() } != 0 {
                        return None;
                    }
                    va += K4;
                }
            }
        }
        for span in spans {
            let mut va = span.start;
            while va < span.end {
                let slot = ((va - KMD_GR_VA_BASE) >> 21) as usize;
                let idx = ((va >> 12) & 511) as usize;
                // All tables and indices were checked under the same lock.
                let page = self.kmd_gr_pts[slot].as_mut().unwrap();
                let entry = span.first + (va - span.start);
                unsafe {
                    page.as_mut_ptr()
                        .cast::<u64>()
                        .add(idx)
                        .write_volatile(entry)
                };
                va += K4;
            }
        }
        fence(Ordering::SeqCst);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_spans_validate_both_endpoints_and_protection() {
        let last_pa = (1u64 << 52) - K4;
        for (start, phys, size) in [
            (KMD_GR_VA_BASE - K4, K4, 4096),
            (KMD_GR_VA_BASE + 1, K4, 4096),
            (KMD_GR_VA_BASE, 0, 4096),
            (KMD_GR_VA_BASE, K4 + 1, 4096),
            (KMD_GR_VA_BASE, K4, 0),
            (KMD_GR_VA_BASE, K4, 4097),
            (KMD_GR_VA_BASE, last_pa, 8192),
            (KMD_SIB_VA_BASE - K4, K4, 8192),
            (KMD_WINDOW_END - K4, K4, 8192),
            (u64::MAX - K4 + 1, K4, 4096),
        ] {
            assert!(Span::new(start, phys, size).is_none());
        }
        for (start, flags) in [
            (KMD_GR_VA_BASE, 0x695),
            (KMD_SIB_VA_BASE - K4, 0x695),
            (KMD_SIB_VA_BASE, 0x68d),
            (KMD_WINDOW_END - K4, 0x68d),
        ] {
            let span = Span::new(start, last_pa, 4096).unwrap();
            assert_eq!(
                (span.start, span.end, span.first),
                (start, start + K4, last_pa | flags)
            );
        }
        // ZCull images take the context encoding inside their own window
        // and may not straddle either edge of it.
        for (start, flags) in [
            (KMD_ZCULL_VA_BASE - K4, 0x68d),
            (KMD_ZCULL_VA_BASE, 0x695),
            (KMD_ZCULL_VA_END - K4, 0x695),
            (KMD_ZCULL_VA_END, 0x68d),
        ] {
            let span = Span::new(start, last_pa, 4096).unwrap();
            assert_eq!(span.first, last_pa | flags);
        }
        for start in [KMD_ZCULL_VA_BASE - K4, KMD_ZCULL_VA_END - K4] {
            assert!(Span::new(start, K4, 8192).is_none());
        }
        let vram = Span::vram(KMD_GR_VA_BASE, 0x7_8000_0000, 4096).unwrap();
        assert_eq!(
            (vram.start, vram.end, vram.first),
            (KMD_GR_VA_BASE, KMD_GR_VA_BASE + K4, 0x7_8000_0691)
        );
        // Video-memory spans end at the sibling window, except inside
        // the ZCull window.
        let zcull = Span::vram(KMD_ZCULL_VA_BASE, 0x7_8400_0000, 8192).unwrap();
        assert_eq!(zcull.first, 0x7_8400_0691);
        assert!(Span::vram(KMD_SIB_VA_BASE, 0x7_8400_0000, 4096).is_none());
        assert!(Span::vram(KMD_ZCULL_VA_BASE - K4, 0x7_8400_0000, 8192).is_none());
        assert!(Span::vram(KMD_ZCULL_VA_END - K4, 0x7_8400_0000, 8192).is_none());
    }
}
