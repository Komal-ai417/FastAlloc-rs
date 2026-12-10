//! Port of `src/page_cache_limit.h`.
//!
//! The page-cache limit from the environment (`FASTALLOC_PAGE_CACHE_MB`).
//! The parse is a pure function of the setting's text, so it is unit-tested
//! on every platform; fresh-process tests cover how the running allocator
//! applies it.

/// Largest number of megabytes the setting may name: a terabyte of
/// retention, and never more than the byte product can hold in usize
/// (4095 MB where usize is 32 bits wide).
pub const fn max_sane_mb() -> usize {
    const K_TERABYTE_MB: u64 = (1u64 << 40) / (1024 * 1024);
    // ~Size(0): the byte product a usize can hold, in megabytes.
    const K_FITTING_MB: u64 = (usize::MAX as u64) / (1024 * 1024);
    if K_TERABYTE_MB < K_FITTING_MB {
        K_TERABYTE_MB as usize
    } else {
        K_FITTING_MB as usize
    }
}

/// The limit in bytes named by the text of FASTALLOC_PAGE_CACHE_MB: a
/// fully-parsed integer in (0, max_sane_mb()], in megabytes. Any other text
/// (none, empty, zero, trailing garbage, out of range) yields default_mb
/// megabytes. ("0 disables the cache" is NOT the contract: the documented
/// default of 64 MB applies to every value that is not accepted.)
pub fn page_cache_limit_bytes(text: Option<&str>, default_mb: usize) -> usize {
    let mut mb = default_mb;
    if let Some(text) = text {
        if !text.is_empty() {
            // Manual fully-parsed digit conversion with overflow guard (the
            // C++ uses strtoull + endptr + errno for exactly this contract).
            let bytes = text.as_bytes();
            let mut v: u64 = 0;
            let mut ok = true;
            for &b in bytes {
                if !b.is_ascii_digit() {
                    ok = false;
                    break;
                }
                v = match v
                    .checked_mul(10)
                    .and_then(|x| x.checked_add((b - b'0') as u64))
                {
                    Some(x) => x,
                    None => {
                        ok = false;
                        break;
                    }
                };
            }
            if ok && v > 0 && v <= max_sane_mb() as u64 {
                mb = v as usize;
            }
        }
    }
    mb * 1024 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sane_values() {
        assert_eq!(page_cache_limit_bytes(Some("32"), 64), 32 * 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some("1"), 64), 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some("1048576"), 64), 1 << 40);
    }

    #[test]
    fn rejects_garbage_and_uses_default() {
        assert_eq!(page_cache_limit_bytes(None, 64), 64 * 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some(""), 64), 64 * 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some("0"), 64), 64 * 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some("12x"), 64), 64 * 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some("x12"), 64), 64 * 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some("-1"), 64), 64 * 1024 * 1024);
        assert_eq!(page_cache_limit_bytes(Some(" 8"), 64), 64 * 1024 * 1024);
        // one terabyte is the cap: anything above is the default
        assert_eq!(
            page_cache_limit_bytes(Some("1048577"), 64),
            64 * 1024 * 1024
        );
        // overflow of the digit product is the default, not a wrap
        assert_eq!(
            page_cache_limit_bytes(Some("99999999999999999999"), 64),
            64 * 1024 * 1024
        );
    }
}
