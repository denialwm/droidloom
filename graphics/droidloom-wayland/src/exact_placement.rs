//! Layer subsurfaces placed on the task's pixel grid
//! (denial-exact-placement-v1), so a direct scene shows each layer where
//! SurfaceFlinger's own composition would.

mod protocol {
    #![allow(
        dead_code,
        non_camel_case_types,
        non_upper_case_globals,
        non_snake_case,
        unused_imports,
        unused_unsafe,
        unused_variables,
        clippy::all,
        missing_docs
    )]
    use wayland_client;
    use wayland_client::protocol::*;
    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocol/denial-exact-placement-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocol/denial-exact-placement-v1.xml");
}

pub(super) use protocol::denial_exact_placement_manager_v1::DenialExactPlacementManagerV1;
pub(super) use protocol::denial_exact_placement_v1::DenialExactPlacementV1;
wayland_client::delegate_noop!(super::App: ignore DenialExactPlacementManagerV1);
wayland_client::delegate_noop!(super::App: ignore DenialExactPlacementV1);
