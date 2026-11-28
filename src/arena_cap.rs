//! Limit glibc's `mmap` thread arena count to 2, bounding per-CPU
//! heap fragmentation. Only on Linux/glibc, host edition, and only when
//! `MALLOC_ARENA_MAX` is unset or empty (operator override).
//!
//! Applied once at the very start of `fn main()`, before `Cli::parse` and
//! before the Tokio runtime exists. `mallopt` is not generally thread-safe to
//! call while other threads are allocating; the call is safe here because the
//! process is still single-threaded — no library init, no logger, no Tokio
//! worker. That pre-runtime ordering is the justification, not any
//! thread-safety guarantee of `mallopt`.

#[cfg(all(target_os = "linux", target_env = "gnu", feature = "host"))]
use std::env;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArenaCap {
    /// Cap applied successfully (`mallopt(M_ARENA_MAX, 2)` returned non-zero).
    Applied,
    /// Operator set `MALLOC_ARENA_MAX` to any non-empty value (Unicode or not).
    EnvOverride,
    /// glibc refused the cap (`mallopt(M_ARENA_MAX, 2)` returned 0).
    Refused,
    /// Platform or edition where the optimization doesn't apply.
    Unsupported,
}

/// Apply the arena cap. Returns the outcome for logging.
///
/// Must be called exactly once, at the top of `fn main()`, before any other
/// library initialization and before the Tokio runtime is created. The cap
/// affects the global allocator, so it must be set before threads are spun up
/// that might each grab their own arena.
pub fn apply_before_runtime() -> ArenaCap {
    #[cfg(all(target_os = "linux", target_env = "gnu", feature = "host"))]
    {
        // `var_os`, not `var`: ANY non-empty value — including one that is not
        // valid Unicode — is an operator override and must never be
        // second-guessed.
        if env::var_os("MALLOC_ARENA_MAX").is_some_and(|val| !val.is_empty()) {
            return ArenaCap::EnvOverride;
        }
        if unsafe { libc::mallopt(libc::M_ARENA_MAX, 2) } == 0 {
            ArenaCap::Refused
        } else {
            ArenaCap::Applied
        }
    }

    #[cfg(not(all(target_os = "linux", target_env = "gnu", feature = "host")))]
    {
        ArenaCap::Unsupported
    }
}

impl ArenaCap {
    /// Log the outcome recorded by [`apply_before_runtime`], strictly by the
    /// variant that was returned — the environment is deliberately not reread.
    ///
    /// Call once after the tracing subscriber is initialized, so the line is
    /// routed correctly. `Refused` always warns; `EnvOverride` is an optional
    /// debug line; `Applied` logs at debug and `Unsupported` is silent.
    pub fn report(self) {
        match self {
            ArenaCap::Applied => {
                tracing::debug!("arena cap applied (M_ARENA_MAX=2)");
            }
            ArenaCap::EnvOverride => {
                tracing::debug!("MALLOC_ARENA_MAX is set; arena cap skipped");
            }
            ArenaCap::Refused => {
                tracing::warn!("mallopt(M_ARENA_MAX, 2) was refused by glibc");
            }
            ArenaCap::Unsupported => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_debug_formats_contain_variant_names() {
        // Verify Debug output for each variant contains the variant name —
        // this is what the out-of-process integration tests match on.
        assert!(format!("{:?}", ArenaCap::Applied).contains("Applied"));
        assert!(format!("{:?}", ArenaCap::EnvOverride).contains("EnvOverride"));
        assert!(format!("{:?}", ArenaCap::Refused).contains("Refused"));
        assert!(format!("{:?}", ArenaCap::Unsupported).contains("Unsupported"));
    }
}
