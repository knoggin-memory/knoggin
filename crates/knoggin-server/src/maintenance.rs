// SPDX-License-Identifier: AGPL-3.0-only
//! Hosted work remains compatible with older writers until deployment admission
//! can prove that only compatible writers are eligible.

/// Which hosted maintenance rules the router may use. The shipped router and
/// offline commands use the mixed rules.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostedMaintenance(bool);

impl HostedMaintenance {
    pub(crate) const fn enabled(self) -> bool {
        self.0
    }

    pub(crate) const fn for_fixture() -> Self {
        Self(true)
    }
}
