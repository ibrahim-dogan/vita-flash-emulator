//! RuffleVita: asks for memory that will be needed soon. The Vita's processor
//! never does so by itself, and what it has to wait for costs as much as a
//! hundred instructions.

/// Asks for the 32 bytes around `at`.
#[inline(always)]
pub fn fetch<T: ?Sized>(at: &T) {
    #[cfg(target_arch = "arm")]
    // SAFETY: `pld` changes nothing and never faults.
    unsafe {
        std::arch::asm!("pld [{0}]", in(reg) std::ptr::from_ref(at).cast::<u8>(), options(nostack, preserves_flags, readonly));
    }
    #[cfg(not(target_arch = "arm"))]
    let _ = at;
}
