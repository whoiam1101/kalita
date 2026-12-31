/*!
 * Tier-1 deterministic `TestBackend` + virtual `now: Millis` test suite for
 * `kalita-tui` (`v0.7.0` foundation).
 */
mod tier1 {
    pub mod support;

    mod command_ring;
    mod composer_and_render;
    mod core_mapping;
    mod interaction;
    mod layout_and_resize;
    mod osc52;
    mod safety_and_approvals;
    mod trust_and_crash;
}
