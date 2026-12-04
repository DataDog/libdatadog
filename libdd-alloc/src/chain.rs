// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::LinearAllocator;
use crate::{AllocError, Allocator};
use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::mem::size_of;
use core::ptr::NonNull;

/// [ChainAllocator] is an arena allocator, meaning that deallocating
/// individual allocations made by this allocator does nothing. Instead, the
/// whole backing memory is dropped at once.  Destructors for these objects
/// are not called automatically and must be done by the caller if it's
/// necessary.
///
/// [ChainAllocator] creates a new [LinearAllocator] when the current one
/// doesn't have enough space for the requested allocation, and then links the
/// new [LinearAllocator] to the previous one, creating a chain. This is where
/// its name comes from.
pub struct ChainAllocator<A: Allocator + Clone> {
    top: UnsafeCell<ChainNodePtr<A>>,
    /// The size hint for the linear allocator's chunk.
    node_size: usize,
    allocator: A,
}

#[derive(Clone, Copy)]
struct ChainNodePtr<A: Allocator> {
    ptr: Option<NonNull<ChainNode<A>>>,
}

impl<A: Allocator> ChainNodePtr<A> {
    #[inline]
    fn as_mut_ptr(&self) -> *mut ChainNode<A> {
        match self.ptr {
            Some(non_null) => non_null.as_ptr(),
            None => core::ptr::null_mut(),
        }
    }
}

impl<A: Allocator> ChainNodePtr<A> {
    const fn new() -> Self {
        Self { ptr: None }
    }

    fn as_ref(&self) -> Option<&ChainNode<A>> {
        // SAFETY: active as long as not-null, never give out mut refs.
        self.ptr.map(|p| unsafe { p.as_ref() })
    }
}

/// The node exists inside the allocation owned by `linear`.
struct ChainNode<A: Allocator> {
    prev: UnsafeCell<ChainNodePtr<A>>,
    linear: LinearAllocator<A>,
}

impl<A: Allocator> ChainNode<A> {
    #[inline]
    fn prev_ptr(&self) -> *mut ChainNode<A> {
        // SAFETY: all references are temporary and do not escape local scope,
        // preventing multiple references.
        unsafe { (*self.prev.get()).as_mut_ptr() }
    }
}

// SAFETY: The allocator owns the list of chunks that back the allocated memory and may thus be
// entirely moved to and used on another thread, as long as `A` can be as well. It is *not* `Sync`
// though, since it uses unsynchronized interior mutability.
unsafe impl<A: Allocator + Clone + Send> Send for ChainAllocator<A> {}

impl<A: Allocator> ChainNode<A> {
    fn remaining_capacity(&self) -> usize {
        self.linear.remaining_capacity()
    }

    fn has_capacity_for(&self, layout: Layout) -> bool {
        self.linear.has_capacity_for(layout)
    }
}

impl<A: Allocator + Clone> ChainAllocator<A> {
    /// The amount of bytes used by the [ChainAllocator] at the start of each
    /// chunk of the chain for bookkeeping.
    pub const CHAIN_NODE_OVERHEAD: usize = size_of::<ChainNode<A>>();

    /// The individual nodes need to be big enough that the overhead of a chain
    /// is worth it. This is somewhat arbitrarily chosen at the moment.
    const MIN_NODE_SIZE: usize = 4 * Self::CHAIN_NODE_OVERHEAD;

    /// Creates a new [ChainAllocator]. The `chunk_size_hint` is used as a
    /// size hint when creating new chunks of the chain. Note that the
    /// [ChainAllocator] will use some bytes at the beginning of each chunk of
    /// the chain. The number of bytes is [Self::CHAIN_NODE_OVERHEAD]. Keep
    /// this in mind when sizing your hint if you are trying to be precise,
    /// such as making sure a specific object fits.
    pub const fn new_in(chunk_size_hint: usize, allocator: A) -> Self {
        Self {
            top: UnsafeCell::new(ChainNodePtr::new()),
            // max is not a const fn, do it manually.
            node_size: if chunk_size_hint < Self::MIN_NODE_SIZE {
                Self::MIN_NODE_SIZE
            } else {
                chunk_size_hint
            },
            allocator,
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&self, min_size: usize) -> Result<(), AllocError> {
        let top = self.top.get();
        let chain_layout = Layout::new::<ChainNode<A>>();

        let node_size = min_size.max(self.node_size);
        let linear = {
            let layout = Layout::from_size_align(node_size, chain_layout.align())
                .map_err(|_| AllocError)?
                .pad_to_align();
            LinearAllocator::new_in(layout, self.allocator.clone())?
        };

        // This shouldn't fail.
        let chain_node_addr = linear
            .allocate(chain_layout)?
            .as_ptr()
            .cast::<ChainNode<A>>();
        let chain_node = {
            // SAFETY: If non-null, this is a valid pointer, and the reference
            // is temporary, as all references for the chain nodes are.
            let ptr = unsafe { (*top).ptr };
            ChainNode {
                prev: UnsafeCell::new(ChainNodePtr { ptr }),
                linear,
            }
        };

        // SAFETY: this is a write operation to freshly allocated memory which
        // has the correct layout.
        unsafe { chain_node_addr.write(chain_node) };

        let chain_node_ptr = ChainNodePtr {
            // SAFETY: derived from allocation (not null).
            ptr: Some(unsafe { NonNull::new_unchecked(chain_node_addr) }),
        };

        // SAFETY: the value is just a pointer, no drops need to occur.
        // Additionally, references are always temporary for the top, so this
        // write will not violate aliasing rules.
        unsafe { self.top.get().write(chain_node_ptr) };

        Ok(())
    }

    fn capacity_helper(mut ptr: *mut ChainNode<A>) -> usize {
        let mut capacity = 0_usize;
        // SAFETY: if non-null, it's a valid pointer. The reference is
        // short-lived as usual to avoid aliasing issues.
        while let Some(chain_node) = unsafe { ptr.as_ref() } {
            capacity += chain_node.linear.reserved_bytes();
            ptr = chain_node.prev_ptr();
        }
        capacity
    }

    fn top_chain_node_ptr(&self) -> *mut ChainNode<A> {
        // SAFETY: This is never exposed to users, and never used internally
        // in a way it will provide simultaneous mutable references.
        unsafe { (*self.top.get()).as_mut_ptr() }
    }

    /// Get the number of bytes allocated, including bytes for overhead.
    /// It does not count space it _could_ allocate still, such as unused space
    /// at the end of the top node in the chain. It does count unallocated
    /// space at the end of previous nodes in the chain.
    pub fn used_bytes(&self) -> usize {
        let mut chain_node_ptr = self.top_chain_node_ptr();
        let Some(chain_node) = (unsafe { chain_node_ptr.as_ref() }) else {
            return 0;
        };

        // The top node is the one that new allocations are made from, so it
        // is likely only partially full.
        let size = {
            let size = chain_node.linear.used_bytes();
            chain_node_ptr = chain_node.prev_ptr();
            size
        };

        // However, the previous nodes in the chain are all full, or at least
        // they should be considered full as any unused space at the end of
        // the allocation won't get used. So fetch `capacity` for previous
        // nodes in the chain.
        let prev_capacity = Self::capacity_helper(chain_node_ptr);
        size + prev_capacity
    }

    /// Get the number of bytes allocated by the underlying allocators for
    /// this chain. This number is greater than or equal to [Self::used_bytes].
    pub fn reserved_bytes(&self) -> usize {
        let ptr = self.top_chain_node_ptr();
        Self::capacity_helper(ptr)
    }

    /// Gets the number of bytes that can be allocated without requesting more
    /// from the underlying allocator.
    pub fn remaining_capacity(&self) -> usize {
        // Only need to look at the top node of the chain, all the previous
        // nodes are considered full.
        let chain_ptr = self.top.get();
        // SAFETY: If non-null, this is a valid pointer, and the reference is
        // temporary, as all references for the chain nodes are.
        let top = unsafe { (*chain_ptr).as_ref() };
        top.map(ChainNode::remaining_capacity).unwrap_or(0)
    }

    /// Can the requested `layout` be allocated without requesting more
    /// from the underlying allocator.
    pub fn has_capacity_for(&self, layout: Layout) -> bool {
        // `allocate` pads the layout to its alignment before allocating, so check the padded
        // layout. Otherwise a layout that fits unpadded could still make `allocate` grow.
        let layout = layout.pad_to_align();
        // Only need to look at the top node of the chain, all the previous
        // nodes are considered full.
        let chain_ptr = self.top.get();
        // SAFETY: If non-null, this is a valid pointer, and the reference is
        // temporary, as all references for the chain nodes are.
        if let Some(top) = unsafe { (*chain_ptr).as_ref() } {
            top.has_capacity_for(layout)
        } else {
            false
        }
    }
}

#[cfg(any(kani, test))]
impl<A: Allocator + Clone> ChainAllocator<A> {
    /// The representation invariant, checked by the Kani proofs and the fuzz tests. Not compiled
    /// into normal builds. (A cyclic chain would loop forever here; under Kani that shows up as an
    /// unwinding failure.)
    pub(crate) fn is_valid(&self) -> bool {
        if self.node_size < Self::MIN_NODE_SIZE {
            return false;
        }
        let mut ptr = self.top_chain_node_ptr();
        // SAFETY: if non-null, it's a valid pointer to a live node.
        while let Some(node) = unsafe { ptr.as_ref() } {
            let linear = &node.linear;
            let ok = linear.is_valid()
                // Each node header is the first allocation in its own chunk: it sits at the start,
                // and its bytes count as used, so `allocate` can never hand them out (which would
                // corrupt the chain).
                && linear.base_ptr() == ptr.cast::<u8>()
                && linear.used_bytes() >= Self::CHAIN_NODE_OVERHEAD;
            if !ok {
                return false;
            }
            ptr = node.prev_ptr();
        }
        true
    }
}

unsafe impl<A: Allocator + Clone> Allocator for ChainAllocator<A> {
    #[cfg_attr(debug_assertions, track_caller)]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Err(AllocError);
        }
        let layout = layout.pad_to_align();

        if !self.has_capacity_for(layout) {
            let header_overhead = size_of::<ChainNode<A>>();
            // Neither addition below can overflow: a padded `Layout` has
            // `size + align - 1 <= isize::MAX`, and the header is small. The checks are kept as
            // a defensive measure.
            let min_size = layout
                .size()
                .checked_add(header_overhead)
                .ok_or(AllocError)?;
            // The item may have an alignment requirement. `align-1` bytes are sufficient to give
            // space for padding.
            let min_size_with_alignment =
                min_size.checked_add(layout.align() - 1).ok_or(AllocError)?;

            self.grow(min_size_with_alignment)?;
        }
        debug_assert!(self.has_capacity_for(layout));

        // At this point:
        //  1. There's a top node.
        //  2. It has enough capacity for the allocation.

        let top = self.top.get();
        let chain_node = unsafe { (*top).as_ref().unwrap_unchecked() };

        debug_assert!(chain_node.remaining_capacity() >= layout.size());

        let result = chain_node.linear.allocate(layout);
        // If this fails, there's a bug in the allocator.
        debug_assert!(result.is_ok());
        result
    }

    unsafe fn deallocate(&self, _ptr: NonNull<u8>, _layout: Layout) {
        // This is an arena. It does batch de-allocation when dropped.
    }
}

impl<A: Allocator + Clone> Drop for ChainAllocator<A> {
    fn drop(&mut self) {
        // SAFETY: top node is alive, type is fine to `read` because it is
        // behind a cell type, so it will not get double-dropped.
        let mut chain_node_ptr = unsafe { self.top.get().read() };

        loop {
            match chain_node_ptr.ptr {
                None => break,
                Some(non_null) => {
                    // SAFETY: the chunk hasn't been dropped yet, so the ptr
                    // to the chunk is alive. The prev pointer of the chunk is
                    // moved to the stack before the chunk is dropped, so it's
                    // alive and valid after the chunk is dropped below.
                    chain_node_ptr = unsafe {
                        // Save to variable to avoid a dangling temporary.
                        let unsafe_cell = core::ptr::addr_of!((*non_null.as_ptr()).prev).read();
                        unsafe_cell.get().read()
                    };

                    // SAFETY: the chunk hasn't been dropped yet, and the
                    // linear allocator lives in the chunk. Moving it to the
                    // stack before dropping it avoids a fringe lifetime issue
                    // which could happen occur with drop_in_place instead.
                    let alloc =
                        unsafe { core::ptr::addr_of_mut!((*non_null.as_ptr()).linear).read() };

                    // The drop will happen anyway, but being explicit.
                    drop(alloc);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::*;
    use allocator_api2::alloc::Global;
    use bolero::TypeGenerator;

    #[test]
    fn fuzz() {
        // avoid SUMMARY: libFuzzer: out-of-memory
        const MAX_SIZE: usize = 0x10000000;

        let size_hint = 0..=MAX_SIZE;
        // Giving large values for align bits can lead to failed allocations
        // This would normally be OK, since the fuzz-test is resilient to this.
        // However, the chain allocator has a debug assert that allocs don't fail, which means that
        // running this in unit-test mode DOES spuriously fail.
        // Clamping the size in unit-test mode avoids the problem while not losing coverage in fuzz
        // test mode.
        let align_bits = 0..32;
        let size = 0..=MAX_SIZE;
        let idx = 0..=MAX_SIZE;
        let val = u8::produce();
        let allocs = Vec::<(usize, u32, usize, u8)>::produce()
            .with()
            .values((size, align_bits, idx, val));
        bolero::check!()
            .with_generator((size_hint, allocs))
            .for_each(|(size_hint, size_align_vec)| {
                let allocator = ChainAllocator::new_in(*size_hint, Global);

                for (size, align_bits, idx, val) in size_align_vec {
                    fuzzer_inner_loop(&allocator, *size, *align_bits, *idx, *val, MAX_SIZE);
                    assert!(allocator.is_valid());
                }
            })
    }

    #[test]
    fn test_basics() {
        let allocator = ChainAllocator::new_in(4096, Global);
        let layout = Layout::new::<[u8; 8]>();
        let ptr = allocator.allocate(layout).unwrap();

        // deallocate doesn't return memory to the allocator, but it shouldn't
        // panic, as that prevents its use in containers like Vec.
        unsafe { allocator.deallocate(ptr.cast(), layout) };
    }

    #[test]
    fn test_large_allocations() {
        let allocator = ChainAllocator::new_in(4096, Global);

        // Force an allocation, so it makes a chunk of the minimum size.
        {
            let ptr = allocator.allocate(Layout::new::<u8>()).unwrap();
            unsafe { allocator.deallocate(ptr.cast(), Layout::new::<u8>()) };
        }
        // Should be a bit less than 4096, but use this over hard-coding a
        // number, to make it more resilient to implementation changes.
        let remaining_capacity = allocator.remaining_capacity();

        // Now make something bigger than the chunk.
        let size = 4 * (remaining_capacity + 1);
        let layout = Layout::from_size_align(size, 1).unwrap();
        let ptr = allocator.allocate(layout).unwrap();
        let actual_size = ptr.len();
        assert!(
            actual_size >= size,
            "failed to allocate large allocation, expected at least {size} bytes, saw {actual_size}"
        );
        // Doesn't return memory, just ensuring we don't panic.
        unsafe { allocator.deallocate(ptr.cast(), layout) };
    }

    /// `has_capacity_for` must predict whether `allocate` grows the chain. `allocate` pads the
    /// layout to its alignment first, so a layout that fits unpadded but not padded must not be
    /// reported as fitting.
    #[test]
    fn test_has_capacity_for_predicts_growth() {
        // A multiple of 8 but not of any larger power of two, so a node's end is only aligned to
        // a small power of two and a larger alignment can need padding there.
        const NODE_SIZE: usize = 4096 + 8;
        for align in [16, 32, 64, 128, 256] {
            for remaining in 1..align {
                let chain = ChainAllocator::new_in(NODE_SIZE, Global);
                chain.allocate(Layout::new::<u8>()).unwrap(); // Creates the first node.
                let fill = chain.remaining_capacity() - remaining;
                chain.allocate(Layout::array::<u8>(fill).unwrap()).unwrap();
                assert_eq!(chain.remaining_capacity(), remaining);

                let layout = Layout::from_size_align(remaining, align).unwrap();
                let fits = chain.has_capacity_for(layout);
                let reserved = chain.reserved_bytes();
                chain.allocate(layout).unwrap();
                let grew = chain.reserved_bytes() > reserved;
                assert_eq!(fits, !grew, "align {align}, {remaining} bytes left");
            }
        }
    }

    #[track_caller]
    fn fill_to_capacity<A: Allocator + Clone>(allocator: &ChainAllocator<A>) {
        let remaining_capacity = allocator.remaining_capacity();
        if remaining_capacity != 0 {
            let layout = Layout::array::<u8>(remaining_capacity).unwrap();
            let ptr = allocator.allocate(layout).unwrap();
            // Doesn't return memory, just ensuring we don't panic.
            unsafe { allocator.deallocate(ptr.cast(), layout) };
            assert_eq!(0, allocator.remaining_capacity());
        }
    }

    #[test]
    fn test_growth() {
        let page_size = crate::os::page_size().unwrap();
        let allocator = ChainAllocator::new_in(page_size, Global);

        let bool_layout = Layout::new::<bool>();

        // test that it fills to capacity a few times.
        for _ in 0..100 {
            fill_to_capacity(&allocator);

            // This check is theoretically redundant because fill_to_capacity
            // ensures this already, but this tests using the public API.
            let size = allocator.used_bytes();
            let capacity = allocator.reserved_bytes();
            assert_eq!(size, capacity);

            // Trigger it to grow.
            let ptr = allocator.allocate(bool_layout).unwrap();

            // Doesn't free, shouldn't panic though.
            unsafe { allocator.deallocate(ptr.cast(), bool_layout) };

            // The growth means there should be many used bytes.
            let size = allocator.used_bytes();
            let capacity = allocator.reserved_bytes();
            assert!(size < capacity, "failed: {size} < {capacity}");
        }

        let reserved_bytes = allocator.reserved_bytes();
        // The allocations can theoretically be over-allocated, so use >= to
        // do the comparison.
        assert!(reserved_bytes >= page_size * 100);

        // Everything is filled to capacity except the last iteration.
        let used_bytes = allocator.used_bytes();
        assert!(
            used_bytes < reserved_bytes,
            "failed: {used_bytes} < {reserved_bytes}"
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs for `ChainAllocator`:
    //! 1. Construction (`new_in`, then optionally one `allocate` of any layout) produces a valid
    //!    chain (`is_valid()`).
    //! 2. From such a chain (empty, or one node with any fill level a real allocation can leave;
    //!    any chunk-size hint), `allocate` with *any* layout keeps it valid and either returns a
    //!    correct block or fails without side effects, and it fails only when it has to.
    //! 3. Dropping such a chain returns every underlying block exactly once.
    //!
    //! Unlike in `linear.rs`, the starting state is built with real calls instead of overwriting
    //! fields: the nodes live inside the stub's buffer, and symbolic writes there make CBMC time
    //! out. One `allocate` of any layout already gives the top node any fill level a real
    //! allocation can leave (header plus at least one byte), and `allocate` only reads the top
    //! node, so deeper chains add nothing for it.

    use super::*;
    use crate::utils::any_layout;
    use core::mem::align_of;
    use core::sync::atomic::{AtomicUsize, Ordering};

    /// Underlying blocks: one node in the starting state, plus one that `allocate` may add. Each
    /// `allocate` asks the underlying allocator at most once (in `grow`), and the stub asserts
    /// that it is never asked for more, so this bound never silently cuts off a path.
    const MAX_BLOCKS: usize = 2;
    /// Each allocation over-allocates by up to this many bytes (chosen per call).
    const MAX_EXTRA: usize = 8;
    /// Room for `MAX_BLOCKS` minimum-size nodes: each takes at most `MIN_NODE_SIZE + MAX_EXTRA`
    /// bytes including alignment padding, since both are multiples of the node alignment (8).
    /// Bigger nodes may not fit; the stub then fails, which is a valid outcome too.
    const BACKING_LEN: usize = MAX_BLOCKS * (ChainAllocator::<Stub>::MIN_NODE_SIZE + MAX_EXTRA);
    /// The stub can align blocks up to the alignment of its buffer.
    const MAX_ALIGN: usize = align_of::<Backing>();
    /// Size of each node's header (`ChainNode`), the first allocation in its chunk.
    const HEADER: usize = ChainAllocator::<Stub>::CHAIN_NODE_OVERHEAD;
    /// Marks a block record as unused or deallocated.
    const FREE: usize = usize::MAX;

    #[repr(C, align(64))]
    struct Backing(UnsafeCell<[u8; BACKING_LEN]>);

    /// One block handed out by the stub.
    struct Block {
        /// Offset into `BACKING`, or `FREE`.
        start: AtomicUsize,
        len: AtomicUsize,
        align: AtomicUsize,
    }

    /// The stub's bookkeeping. Atomics only provide interior mutability in a static; there is
    /// no concurrency.
    struct State {
        /// Offset of the first unused byte in `BACKING`.
        next: AtomicUsize,
        /// Number of blocks handed out so far.
        count: AtomicUsize,
        /// Number of requests refused so far.
        refusals: AtomicUsize,
        blocks: [Block; MAX_BLOCKS],
    }

    // SAFETY: Kani proofs are single-threaded.
    unsafe impl Sync for Backing {}

    // The stub's state lives in statics, so `Stub` is a ZST. A stub with fields would be copied
    // into every chain node, i.e. into arena memory, and CBMC would have to resolve a pointer
    // read back from raw bytes on every call, which doesn't finish. The buffer is a separate
    // static from the bookkeeping because CBMC treats each object as a unit, so every counter
    // update would otherwise cost as much as rewriting the buffer.
    static BACKING: Backing = Backing(UnsafeCell::new([0; BACKING_LEN]));
    static STATE: State = State {
        next: AtomicUsize::new(0),
        count: AtomicUsize::new(0),
        refusals: AtomicUsize::new(0),
        blocks: [const {
            Block {
                start: AtomicUsize::new(FREE),
                len: AtomicUsize::new(0),
                align: AtomicUsize::new(0),
            }
        }; MAX_BLOCKS],
    };

    fn get(cell: &AtomicUsize) -> usize {
        cell.load(Ordering::Relaxed)
    }

    fn set(cell: &AtomicUsize, value: usize) {
        cell.store(value, Ordering::Relaxed)
    }

    /// (number of live blocks, their total length).
    fn live_blocks() -> (usize, usize) {
        let (mut count, mut len) = (0, 0);
        for block in &STATE.blocks {
            if get(&block.start) != FREE {
                count += 1;
                len += get(&block.len);
            }
        }
        (count, len)
    }

    /// Underlying allocator: bump-allocates up to `MAX_BLOCKS` blocks from `BACKING`. Each call
    /// picks its own over-allocation, and may fail. `deallocate` asserts that it gets back a live
    /// block with its original layout, so double frees and layout mismatches fail the proof.
    #[derive(Clone, Copy)]
    struct Stub;

    unsafe impl Allocator for Stub {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            let i = get(&STATE.count);
            assert!(
                i < MAX_BLOCKS,
                "more underlying allocations than this proof expects"
            );
            // `grow` only asks for the node alignment, so the stub never needs to refuse an
            // alignment; this assert would flag a change.
            assert!(
                layout.align() <= MAX_ALIGN,
                "alignment above the stub's buffer"
            );
            let extra: usize = kani::any_where(|extra| *extra <= MAX_EXTRA);
            let start = get(&STATE.next).next_multiple_of(layout.align());
            let fails = kani::any::<bool>()
                || layout.size() > BACKING_LEN
                || start + layout.size() + extra > BACKING_LEN;
            if fails {
                set(&STATE.refusals, get(&STATE.refusals) + 1);
                return Err(AllocError);
            }
            let len = layout.size() + extra;
            let block = &STATE.blocks[i];
            set(&block.start, start);
            set(&block.len, len);
            set(&block.align, layout.align());
            set(&STATE.count, i + 1);
            set(&STATE.next, start + len);
            // SAFETY: start + len <= BACKING_LEN.
            let ptr = unsafe { BACKING.0.get().cast::<u8>().add(start) };
            Ok(NonNull::slice_from_raw_parts(
                NonNull::new(ptr).unwrap(),
                len,
            ))
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            let start = ptr.as_ptr() as usize - BACKING.0.get() as usize;
            let block = STATE.blocks.iter().find(|block| get(&block.start) == start);
            let block = block.expect("not a live block");
            assert_eq!(get(&block.len), layout.size());
            assert_eq!(get(&block.align), layout.align());
            set(&block.start, FREE);
        }
    }

    /// A `ChainAllocator` in an arbitrary state reachable with at most one allocation: any
    /// chunk-size hint, then optionally one `allocate` of any layout (which may create the first
    /// node, with any fill level a real allocation can leave).
    fn any_valid() -> ChainAllocator<Stub> {
        let chain = ChainAllocator::new_in(kani::any(), Stub);
        if kani::any() {
            if let Some(layout) = any_layout() {
                let _ = chain.allocate(layout);
            }
        }
        assert!(chain.is_valid()); // Step 1: construction establishes validity.
        chain
    }

    /// The top node's (address, fill level); (null, 0) for an empty chain.
    fn top(chain: &ChainAllocator<Stub>) -> (*mut ChainNode<Stub>, usize) {
        let ptr = chain.top_chain_node_ptr();
        // SAFETY: if non-null, it's a valid pointer to a live node.
        let used = unsafe { ptr.as_ref() }.map_or(0, |node| node.linear.used_bytes());
        (ptr, used)
    }

    /// Whether the chunk `grow` would request for `layout` is too big to be a `Layout`. Mirrors
    /// `allocate` and `grow`: padded size + node header + `align - 1` bytes for alignment padding,
    /// at least the chain's `node_size`. The additions can't overflow (Kani checks this): a valid
    /// `Layout` keeps its padded size plus `align - 1` within `isize::MAX`.
    fn new_node_too_big(chain: &ChainAllocator<Stub>, layout: Layout) -> bool {
        let min_size = layout.pad_to_align().size() + HEADER + (layout.align() - 1);
        let node_size = min_size.max(chain.node_size);
        Layout::from_size_align(node_size, align_of::<ChainNode<Stub>>()).is_err()
    }

    // Both proofs: `unwind(3)` because the longest loops walk at most two nodes; `minisat`
    // because it was faster than Kani's default solver while developing these proofs.

    /// Step 2: from any valid chain, `allocate(any layout)` keeps the chain valid and either
    /// - returns an aligned block of exactly the padded size, which is the newest allocation in the
    ///   top node: it starts after the old fill level (or after the header of a new node) and ends
    ///   at the new fill level, so it can't overlap an earlier block or a node header. Writing any
    ///   byte anywhere in the block leaves the chain valid. A new node is added exactly when the
    ///   padded layout didn't fit; it links to the old top and is at least the chunk-size hint; or
    /// - fails without changing anything, which happens exactly when the layout is zero-sized, the
    ///   underlying allocator refused, or the new node would be too big to be a `Layout`.
    ///
    /// Either way, data written earlier to the top node is unchanged.
    #[kani::proof]
    #[kani::unwind(3)]
    #[kani::solver(minisat)]
    fn chain_allocate_is_correct() {
        if let Some(layout) = any_layout() {
            let chain = any_valid();
            // `allocate` rounds the size up to the alignment before checking capacity, so ask
            // about the padded layout. `has_capacity_for(layout)` itself can say "fits" while
            // `allocate` still grows: when the node's end is less aligned than `layout.align()`
            // and `layout.size()` isn't a multiple of it, the unpadded size fits but the padded
            // one doesn't.
            let fits = chain.has_capacity_for(layout.pad_to_align());
            let unpadded_fits = chain.has_capacity_for(layout);
            let (top_before, used_before) = top(&chain);
            let blocks_before = live_blocks();
            // Caller data in a block handed out earlier: any byte between the top node's header
            // and its old fill level, set to any value. Neither `allocate` nor writes to the new
            // block may change it.
            let old = (used_before > HEADER).then(|| {
                // SAFETY: the fill level is above zero, so there is a top node.
                let base = unsafe { &*top_before }.linear.base_ptr();
                let i = kani::any_where(|i: &usize| HEADER <= *i && *i < used_before);
                let byte: u8 = kani::any();
                // SAFETY: `i < used_before`, so this is inside the top node's reservation.
                unsafe { base.add(i).write(byte) };
                (base, i, byte)
            });
            let refusals_before = get(&STATE.refusals);

            let result = chain.allocate(layout);
            // `allocate` fails exactly when it has to: the layout is zero-sized, the underlying
            // allocator refused, or the chunk it needs is too big to be a `Layout`.
            let refused = get(&STATE.refusals) != refusals_before;
            let too_big = !fits && new_node_too_big(&chain, layout);
            assert_eq!(result.is_err(), layout.size() == 0 || refused || too_big);

            match result {
                Ok(block) => {
                    // Where the block is: aligned, large enough, and the newest allocation in
                    // the top node (it ends exactly at the node's new fill level).
                    let start = block.as_ptr().cast::<u8>() as usize;
                    assert!(start.is_multiple_of(layout.align()));
                    assert_eq!(block.len(), layout.pad_to_align().size());
                    let (top_ptr, used) = top(&chain);
                    // SAFETY: allocation succeeded, so there is a top node.
                    let top_node = unsafe { &*top_ptr };
                    let base = top_node.linear.base_ptr() as usize;
                    assert_eq!(start + block.len(), base + used);

                    // Whether the chain grew: exactly when the layout didn't fit. A new node
                    // links to the old top, and its block starts after the node's header;
                    // otherwise the block starts after the old fill level.
                    let grew = top_ptr != top_before;
                    assert_eq!(grew, !fits);
                    if grew {
                        assert_eq!(top_node.prev_ptr(), top_before);
                        assert!(top_node.linear.reserved_bytes() >= chain.node_size);
                        assert!(start >= base + HEADER);
                    } else {
                        assert!(start >= base + used_before);
                    }
                    kani::cover!(grew && !top_before.is_null(), "grew a non-empty chain");
                    kani::cover!(
                        !grew && start > base + used_before,
                        "padding before the block"
                    );
                    kani::cover!(unpadded_fits && !fits, "fits unpadded, grows padded");
                    kani::cover!(old.is_some(), "allocated after earlier data");

                    // The caller owns the block: writing any byte anywhere in it must leave the
                    // node headers intact (checked by `is_valid()` below and by the drop).
                    let i = kani::any_where(|i: &usize| *i < block.len());
                    // SAFETY: `i < block.len()`, so the write is inside the block. (Kani's own
                    // bounds check only covers the whole `BACKING` buffer, which also holds the
                    // other node.)
                    unsafe { block.as_ptr().cast::<u8>().add(i).write(kani::any()) };
                }
                Err(_) => {
                    assert_eq!(top(&chain), (top_before, used_before));
                    assert_eq!(live_blocks(), blocks_before);
                    // Every way `allocate` can fail is reached.
                    kani::cover!(layout.size() == 0, "zero-sized layout");
                    kani::cover!(
                        too_big && layout.size() != 0,
                        "new node too big to be a `Layout`"
                    );
                    kani::cover!(refused && top_before.is_null(), "refused on an empty chain");
                    kani::cover!(
                        refused && !top_before.is_null(),
                        "refused on a non-empty chain"
                    );
                }
            }
            if let Some((base, i, byte)) = old {
                // SAFETY: as above; the node is still alive.
                assert_eq!(unsafe { base.add(i).read() }, byte);
            }
            assert!(chain.is_valid());
        }
        assert_eq!(live_blocks().0, 0, "underlying block leaked");
    }

    /// Step 3: dropping a valid chain, or that chain after one more `allocate` of any layout
    /// (which may add a second node), returns every underlying block exactly once. Before the
    /// drop, the size getters agree with the underlying blocks: `reserved_bytes()` is their total
    /// length and `used_bytes() + remaining_capacity() == reserved_bytes()`. (Kept out of
    /// `chain_allocate_is_correct` to keep each proof's run time down.)
    #[kani::proof]
    #[kani::unwind(3)]
    #[kani::solver(minisat)]
    fn chain_drop_frees_every_node_and_sizes_agree() {
        {
            let chain = any_valid();
            if kani::any() {
                if let Some(layout) = any_layout() {
                    let _ = chain.allocate(layout);
                }
            }
            let (count, reserved) = live_blocks();
            assert_eq!(chain.reserved_bytes(), reserved);
            assert_eq!(chain.used_bytes() + chain.remaining_capacity(), reserved);
            kani::cover!(count == 1, "one node");
            kani::cover!(count == 2, "two nodes");
        }
        assert_eq!(live_blocks().0, 0, "underlying block leaked");
    }
}
