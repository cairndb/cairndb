//! CairnDB: a local-first database. Records live on the device, sync between devices, and merge
//! with a rule per field.
//!
//! This crate is the public facade. It is empty for now: the core arrives in phase 1, once the
//! records-and-queries foundation is chosen. See the repository's `ROADMAP.md`.

/// The version of this crate, shared by every CairnDB crate and package.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_has_three_parts() {
        assert_eq!(VERSION.split('.').count(), 3);
    }
}
