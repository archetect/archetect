use serde::{Deserialize, Serialize};

/// Cache-side config: where pinned sources may come from besides git itself. Every field is
/// optional; an absent section leaves the git cache exactly as it always behaved.
///
/// ```yaml
/// cache:
///   bundle_mirror: https://mirror.example.com/bundles
/// ```
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ConfigurationCacheSection {
    /// Base URL of a bundle mirror. For a pinned commit not yet cached, archetect first asks for
    /// `<bundle_mirror>/<repo-hash>/<commit>.bundle` (plain GET, no credentials, no redirects,
    /// bounded); any miss falls back to git. Git verifies what a bundle holds by its commit id,
    /// so the mirror needs no trust of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bundle_mirror: Option<String>,
}

impl ConfigurationCacheSection {
    pub fn bundle_mirror(&self) -> Option<&str> {
        self.bundle_mirror.as_deref()
    }

    pub fn with_bundle_mirror(mut self, base: impl Into<String>) -> Self {
        self.bundle_mirror = Some(base.into());
        self
    }
}
