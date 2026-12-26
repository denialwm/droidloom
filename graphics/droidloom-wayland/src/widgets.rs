//! Android `AppWidget` host client for `denial-widget-v1`.
//!
//! Bridges Denial's `denial_widget_manager_v1` / `denial_widget_source_v1` /
//! `denial_widget_v1` protocol with Android's lazy `com.android.systemui:widgets`
//! host over `widgets.sock` (`HostChannel.WIDGETS`, `SOCK_SEQPACKET`) and per-widget
//! born-laned `DLN1` frame lanes (zero `SurfaceFlinger` buffers).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use droidloom_denial_ipc::identity::{aid, is_android};
use droidloom_denial_ipc::{IpcError, SeqPacket, SeqPacketListener};
use droidloom_denial_protocol::MAX_PACKET_BYTES;
use droidloom_surface_bridge::lane;
use droidloom_surface_bridge::layers::Buffer as LaneBuffer;
use droidloom_syncobj::{SyncobjDevice, WaylandTimeline};
use serde::{Deserialize, Serialize};
use smithay_client_toolkit::compositor::Region;
use smithay_client_toolkit::dmabuf::DmabufFeedback;
use wayland_client::backend::ObjectId;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_buffer, wl_output, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{
    self, WpFractionalScaleV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1;
use wayland_protocols::wp::linux_drm_syncobj::v1::client::{
    wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
    wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use crate::{App, BufferSync, FRACTIONAL_SCALE_DENOMINATOR, PresenterError, density, split_point};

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
        clippy::pedantic,
        missing_docs
    )]
    use wayland_client;
    use wayland_client::protocol::*;
    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocol/denial-widget-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocol/denial-widget-v1.xml");
}

pub(super) use protocol::denial_widget_manager_v1::DenialWidgetManagerV1;
pub(super) use protocol::denial_widget_source_v1::{self, DenialWidgetSourceV1};
pub(super) use protocol::denial_widget_v1::{self, DenialWidgetV1};

wayland_client::delegate_noop!(App: ignore DenialWidgetManagerV1);

const PROVIDER_ID: &str = "droidloom";
const WIDGET_BRIDGE_ABI: u32 = 1;
const MAX_OUTBOUND_QUEUE: usize = 256;
const MAX_PREVIEW_BYTES: usize = 4 * 1024 * 1024;
const MAX_PREVIEW_CHUNKS: usize = 160;
const MAX_PENDING_CONFIGURES: usize = 16;
const MAX_LANE_BUFFERS: usize = 16;

/// Wayland user data tag for `DenialWidgetV1` proxies.
#[derive(Clone, Copy, Debug)]
pub(super) struct WidgetTag;

/// Wayland user data tag for per-widget `WpFractionalScaleV1` proxies.
#[derive(Clone, Debug)]
pub(super) struct WidgetScaleTag(pub String);

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GuestPacket {
    CatalogBegin {
        generation: u64,
        #[serde(default)]
        count: usize,
    },
    CatalogIcon {
        generation: u64,
        app_id: String,
        png_base64: String,
    },
    CatalogWidget {
        generation: u64,
        kind: String,
        app_id: String,
        app_name: String,
        label: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        has_icon: bool,
        #[serde(default = "default_true")]
        in_picker: bool,
        default_width: u32,
        default_height: u32,
        min_width: u32,
        min_height: u32,
        #[serde(default)]
        max_width: u32,
        #[serde(default)]
        max_height: u32,
        #[serde(default)]
        target_cols: u32,
        #[serde(default)]
        target_rows: u32,
        #[serde(default)]
        resize_axes: u32,
        #[serde(default)]
        needs_setup: bool,
        #[serde(default)]
        reconfigurable: bool,
        preview_key: String,
    },
    CatalogEnd {
        generation: u64,
    },
    PreviewChunk {
        serial: u32,
        kind: String,
        preview_key: String,
        width: u32,
        height: u32,
        seq: usize,
        total: usize,
        data_base64: String,
    },
    PreviewFailed {
        serial: u32,
        kind: String,
    },
    WidgetStatus {
        instance_id: String,
        status: u32,
        #[serde(default)]
        time_sensitive: bool,
        #[serde(default)]
        reconfigurable: bool,
    },
    WidgetGestureRegions {
        instance_id: String,
        #[serde(default)]
        vertical: Vec<[i32; 4]>,
        #[serde(default)]
        horizontal: Vec<[i32; 4]>,
    },
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
struct ManifestFile {
    version: u32,
    provider: &'static str,
    generation: u64,
    widgets: Vec<ManifestWidget>,
}

#[derive(Debug, Serialize)]
struct ManifestWidget {
    kind: String,
    app_id: String,
    app_name: String,
    label: String,
    description: String,
    icon_path: Option<String>,
    icon_name: Option<String>,
    in_picker: bool,
    default_width: u32,
    default_height: u32,
    min_width: u32,
    min_height: u32,
    max_width: u32,
    max_height: u32,
    target_cols: u32,
    target_rows: u32,
    resize_axes: u32,
    needs_setup: bool,
    reconfigurable: bool,
    preview_key: String,
}

struct CatalogBuilder {
    generation: u64,
    widgets: Vec<ManifestWidget>,
    icons: BTreeMap<String, Vec<u8>>,
}

struct PendingPreview {
    kind: String,
    preview_key: String,
    width: u32,
    height: u32,
    total: usize,
    chunks: Vec<Option<Vec<u8>>>,
    total_bytes: usize,
}

struct WidgetBuffer {
    metadata: LaneBuffer,
    buffer: wl_buffer::WlBuffer,
    sync: BufferSync,
    planes: Vec<OwnedFd>,
    unregistered: bool,
}

impl Drop for WidgetBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

struct WidgetRead {
    buffer_id: u64,
    frame: u64,
    point: u64,
    fence_sent: bool,
}

struct WidgetLane {
    generation: u32,
    socket: SeqPacket,
    releases: SeqPacket,
    buffers: BTreeMap<u64, WidgetBuffer>,
    reads: Vec<WidgetRead>,
}

struct WidgetInstance {
    instance_id: String,
    token: String,
    kind: String,
    provider_package: Option<String>,
    proxy: DenialWidgetV1,
    surface: wl_surface::WlSurface,
    viewport: WpViewport,
    fractional_scale: WpFractionalScaleV1,
    sync_surface: Option<WpLinuxDrmSyncobjSurfaceV1>,
    entered_output: Option<wl_output::WlOutput>,
    scale_120: u32,
    logical_size: (u32, u32),
    pending_configures: VecDeque<(u32, u32, u32)>,
    sizes_logical: Vec<(u32, u32)>,
    live: bool,
    on_light_bg: bool,
    added_pending: bool,
    factory_host: SeqPacket,
    factory_guest_fd: Option<OwnedFd>,
    lane: Option<WidgetLane>,
    last_dpi: u32,
    last_sent_px: (u32, u32),
}

impl WidgetInstance {
    fn physical_size(&self) -> (u32, u32) {
        (
            scale_logical(self.logical_size.0, self.scale_120),
            scale_logical(self.logical_size.1, self.scale_120),
        )
    }

    fn dpi(&self, output_name: Option<&str>, densities: &density::Densities) -> u32 {
        let configured = densities.dpi(output_name, self.scale_120);
        if configured > 0 {
            configured
        } else {
            default_dpi(self.scale_120)
        }
    }

    fn sizes_dp(&self, output_name: Option<&str>, densities: &density::Densities) -> Vec<[f64; 2]> {
        let dpi = self.dpi(output_name, densities);
        let dp_per_logical = dp_per_logical_px(dpi, self.scale_120);
        let source = if self.sizes_logical.is_empty() {
            if self.logical_size.0 > 0 && self.logical_size.1 > 0 {
                vec![self.logical_size]
            } else {
                Vec::new()
            }
        } else {
            self.sizes_logical.clone()
        };
        source
            .into_iter()
            .filter(|&(w, h)| w > 0 && h > 0)
            .map(|(w, h)| [f64::from(w) * dp_per_logical, f64::from(h) * dp_per_logical])
            .collect()
    }

    fn reset_lane(&mut self) {
        if let Some(lane) = self.lane.take() {
            let _ = lane
                .socket
                .send_record(&lane::revoked(lane.generation), &[]);
        }
    }

    fn destroy_wayland(mut self) {
        self.reset_lane();
        if let Some(sync) = self.sync_surface.take() {
            sync.destroy();
        }
        self.fractional_scale.destroy();
        self.viewport.destroy();
        self.proxy.destroy();
        self.surface.destroy();
    }
}

/// Manages Denial's optional `denial-widget-v1` protocol and Android's `:widgets` bridge.
pub(super) struct Widgets {
    manager: Option<DenialWidgetManagerV1>,
    source: Option<DenialWidgetSourceV1>,
    rejected: bool,
    socket_path: PathBuf,
    listener: Option<SeqPacketListener>,
    guest: Option<SeqPacket>,
    outbound: VecDeque<(Vec<u8>, Option<OwnedFd>)>,
    instances: BTreeMap<String, WidgetInstance>,
    surface_to_id: HashMap<ObjectId, String>,
    touch_contacts: BTreeMap<i32, (String, (f64, f64))>,
    pointer_contact: Option<(String, (f64, f64))>,
    instances_done: Option<bool>,
    catalog_builder: Option<CatalogBuilder>,
    pending_previews: BTreeMap<u32, PendingPreview>,
    requested_previews: BTreeMap<u32, (u32, u32)>,
    data_dir: Option<PathBuf>,
    preview_cache_dir: Option<PathBuf>,
    next_token_seq: u64,
}

impl Widgets {
    pub(super) fn new(
        socket_path: PathBuf,
        globals: &GlobalList,
        qh: &QueueHandle<App>,
    ) -> io::Result<Self> {
        let manager: Option<DenialWidgetManagerV1> = globals.bind(qh, 1..=1, ()).ok();
        let source = manager
            .as_ref()
            .map(|mgr| mgr.register_source(PROVIDER_ID.to_owned(), qh, ()));

        let listener = if manager.is_some() {
            match fs::symlink_metadata(&socket_path) {
                Ok(m) if m.file_type().is_socket() => fs::remove_file(&socket_path)?,
                Ok(_) => return Err(io::Error::other("widgets endpoint is not a socket")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            let l = SeqPacketListener::bind(&socket_path).map_err(ipc_to_io)?;
            // Private host parent and system-only guest mount protect this path.
            fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o666))?;
            l.set_nonblocking(true).map_err(ipc_to_io)?;
            Some(l)
        } else {
            None
        };

        let (data_dir, preview_cache_dir) = resolve_widget_dirs(
            env::var_os("XDG_DATA_HOME"),
            env::var_os("XDG_CACHE_HOME"),
            env::var_os("HOME"),
        );

        Ok(Self {
            manager,
            source,
            rejected: false,
            socket_path,
            listener,
            guest: None,
            outbound: VecDeque::new(),
            instances: BTreeMap::new(),
            surface_to_id: HashMap::new(),
            touch_contacts: BTreeMap::new(),
            pointer_contact: None,
            instances_done: None,
            catalog_builder: None,
            pending_previews: BTreeMap::new(),
            requested_previews: BTreeMap::new(),
            data_dir,
            preview_cache_dir,
            next_token_seq: 1,
        })
    }

    pub(super) fn has_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        self.surface_to_id.contains_key(&surface.id())
    }

    /// Appends all widget-related descriptors to the presenter's main `poll(2)` set.
    pub(super) fn collect_poll_fds(&self, out: &mut Vec<(RawFd, i16)>) {
        if let Some(listener) = &self.listener {
            out.push((listener.as_fd().as_raw_fd(), libc::POLLIN));
        }
        if let Some(guest) = &self.guest {
            let mut events = libc::POLLIN;
            if !self.outbound.is_empty() {
                events |= libc::POLLOUT;
            }
            out.push((guest.as_fd().as_raw_fd(), events));
        }
        for inst in self.instances.values() {
            out.push((inst.factory_host.as_fd().as_raw_fd(), libc::POLLIN));
            if let Some(lane) = &inst.lane {
                out.push((lane.socket.as_fd().as_raw_fd(), libc::POLLIN));
                for buf in lane.buffers.values() {
                    if let Some(event) = buf.sync.release_wakeup.as_ref() {
                        out.push((event.as_raw_fd(), libc::POLLIN));
                    }
                }
            }
        }
    }

    /// True if any widget buffer has an in-flight read without an eventfd wakeup.
    pub(super) fn needs_release_poll_fallback(&self) -> bool {
        self.instances.values().any(|inst| {
            inst.lane.as_ref().is_some_and(|lane| {
                lane.reads.iter().any(|read| {
                    lane.buffers
                        .get(&read.buffer_id)
                        .is_some_and(|b| b.sync.release_wakeup.is_none())
                })
            })
        })
    }

    fn queue_json(&mut self, value: &serde_json::Value, fd: Option<OwnedFd>) {
        if self.guest.is_none() {
            return;
        }
        let Ok(bytes) = serde_json::to_vec(value) else {
            return;
        };
        if bytes.is_empty() || bytes.len() > MAX_PACKET_BYTES {
            return;
        }
        while self.outbound.len() >= MAX_OUTBOUND_QUEUE {
            self.outbound.pop_front();
        }
        self.outbound.push_back((bytes, fd));
        self.flush_outbound();
    }

    fn flush_outbound(&mut self) {
        let Some(guest) = self.guest.as_ref() else {
            self.outbound.clear();
            return;
        };
        let mut disconnect = false;
        while let Some((bytes, fd)) = self.outbound.front() {
            let fds: Vec<BorrowedFd<'_>> = fd.iter().map(AsFd::as_fd).collect();
            match guest.send_record(bytes, &fds) {
                Ok(()) => {
                    self.outbound.pop_front();
                }
                Err(IpcError::Io(ref e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    eprintln!("Droidloom widgets bridge write failed: {error}");
                    disconnect = true;
                    break;
                }
            }
        }
        if disconnect {
            self.disconnect_guest();
        }
    }

    fn disconnect_guest(&mut self) {
        self.guest = None;
        self.outbound.clear();
        self.catalog_builder = None;
        self.requested_previews.clear();
        for (serial, pending) in std::mem::take(&mut self.pending_previews) {
            if let Some(source) = &self.source {
                source.preview_failed(serial, pending.kind);
            }
        }
        for inst in self.instances.values_mut() {
            inst.reset_lane();
        }
    }

    fn next_token(&mut self) -> String {
        let seq = self.next_token_seq;
        self.next_token_seq = self.next_token_seq.wrapping_add(1).max(1);
        format!("w{seq:08x}")
    }

    fn send_hello(&mut self, dpi_per_scale: f64) {
        let msg = serde_json::json!({
            "type": "hello",
            "abi": WIDGET_BRIDGE_ABI,
            "dpi_per_scale": dpi_per_scale,
        });
        self.queue_json(&msg, None);
    }

    fn send_instance_packet(
        &mut self,
        instance_id: &str,
        output_name: Option<&str>,
        densities: &density::Densities,
        added: bool,
    ) {
        let Some(inst) = self.instances.get_mut(instance_id) else {
            return;
        };
        let (w_px, h_px) = inst.physical_size();
        let dpi = inst.dpi(output_name, densities);
        let sizes_dp = inst.sizes_dp(output_name, densities);
        inst.last_dpi = dpi;
        inst.last_sent_px = (w_px, h_px);
        let dup_fd = inst
            .factory_guest_fd
            .as_ref()
            .and_then(|fd| fd.try_clone().ok());
        let msg = serde_json::json!({
            "type": "instance",
            "instance_id": inst.instance_id,
            "token": inst.token,
            "kind": inst.kind,
            "added": added,
            "sizes_dp": sizes_dp,
            "width_px": w_px,
            "height_px": h_px,
            "dpi": dpi,
            "live": inst.live,
            "on_light_bg": inst.on_light_bg,
        });
        self.queue_json(&msg, dup_fd);
    }

    fn send_configure_if_changed(
        &mut self,
        instance_id: &str,
        output_name: Option<&str>,
        densities: &density::Densities,
        force: bool,
    ) {
        let Some(inst) = self.instances.get_mut(instance_id) else {
            return;
        };
        let (w_px, h_px) = inst.physical_size();
        let dpi = inst.dpi(output_name, densities);
        if !force && inst.last_sent_px == (w_px, h_px) && inst.last_dpi == dpi {
            return;
        }
        let sizes_dp = inst.sizes_dp(output_name, densities);
        inst.last_dpi = dpi;
        inst.last_sent_px = (w_px, h_px);
        let msg = serde_json::json!({
            "type": "configure",
            "instance_id": inst.instance_id,
            "width_px": w_px,
            "height_px": h_px,
            "dpi": dpi,
            "sizes_dp": sizes_dp,
        });
        self.queue_json(&msg, None);
    }

    fn clear_contacts_for_instance(&mut self, instance_id: &str) {
        self.touch_contacts
            .retain(|_, (owner, _)| owner != instance_id);
        if self
            .pointer_contact
            .as_ref()
            .is_some_and(|(owner, _)| owner == instance_id)
        {
            self.pointer_contact = None;
        }
    }

    fn finish_catalog(&mut self, generation: u64) {
        let Some(builder) = self.catalog_builder.take() else {
            return;
        };
        if builder.generation != generation {
            return;
        }
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        if let Err(error) = write_catalog_atomic(&dir, builder) {
            eprintln!("Droidloom failed to write widget catalog manifest: {error}");
            return;
        }
        if let Some(source) = &self.source
            && !self.rejected
        {
            let gen32 = u32::try_from(generation).unwrap_or(u32::MAX);
            source.catalog_changed(gen32);
        }
    }

    fn handle_preview_chunk(&mut self, chunk: PreviewChunkArgs) {
        if chunk.total == 0
            || chunk.total > MAX_PREVIEW_CHUNKS
            || chunk.seq >= chunk.total
            || !valid_preview_key(&chunk.preview_key)
            || chunk.width == 0
            || chunk.height == 0
            || chunk.width > 2048
            || chunk.height > 2048
        {
            if let Some(source) = &self.source {
                source.preview_failed(chunk.serial, chunk.kind);
            }
            self.pending_previews.remove(&chunk.serial);
            self.requested_previews.remove(&chunk.serial);
            return;
        }
        let Ok(raw) = decode_base64(&chunk.data_base64) else {
            if let Some(source) = &self.source {
                source.preview_failed(chunk.serial, chunk.kind);
            }
            self.pending_previews.remove(&chunk.serial);
            self.requested_previews.remove(&chunk.serial);
            return;
        };
        let entry = self
            .pending_previews
            .entry(chunk.serial)
            .or_insert_with(|| PendingPreview {
                kind: chunk.kind.clone(),
                preview_key: chunk.preview_key.clone(),
                width: chunk.width,
                height: chunk.height,
                total: chunk.total,
                chunks: vec![None; chunk.total],
                total_bytes: 0,
            });
        if entry.total != chunk.total
            || entry.kind != chunk.kind
            || entry.preview_key != chunk.preview_key
            || entry.total_bytes.saturating_add(raw.len()) > MAX_PREVIEW_BYTES
        {
            self.pending_previews.remove(&chunk.serial);
            self.requested_previews.remove(&chunk.serial);
            if let Some(source) = &self.source {
                source.preview_failed(chunk.serial, chunk.kind);
            }
            return;
        }
        if entry.chunks[chunk.seq].is_none() {
            entry.total_bytes += raw.len();
            entry.chunks[chunk.seq] = Some(raw);
        }
        if entry.chunks.iter().all(Option::is_some) {
            let Some(done) = self.pending_previews.remove(&chunk.serial) else {
                return;
            };
            let (cache_w, cache_h) = self
                .requested_previews
                .remove(&chunk.serial)
                .unwrap_or((done.width, done.height));
            let mut png = Vec::with_capacity(done.total_bytes);
            for part in done.chunks.into_iter().flatten() {
                png.extend_from_slice(&part);
            }
            let written = self.preview_cache_dir.as_deref().is_some_and(|dir| {
                write_preview_atomic(dir, &done.preview_key, cache_w, cache_h, &png).is_ok()
            });
            if let Some(source) = &self.source
                && !self.rejected
            {
                if written {
                    source.preview_ready(chunk.serial, done.kind);
                } else {
                    source.preview_failed(chunk.serial, done.kind);
                }
            }
        }
    }
}

impl Drop for Widgets {
    fn drop(&mut self) {
        if self.listener.is_some() {
            let _ = fs::remove_file(&self.socket_path);
        }
        if let Some(source) = self.source.take() {
            source.destroy();
        }
        if let Some(manager) = self.manager.take() {
            manager.destroy();
        }
    }
}

struct PreviewChunkArgs {
    serial: u32,
    kind: String,
    preview_key: String,
    width: u32,
    height: u32,
    seq: usize,
    total: usize,
    data_base64: String,
}

/// Accumulated widget scroll deltas within one pointer frame.
pub(super) struct WidgetScroll {
    pub instance_id: String,
    pub position: (f64, f64),
    pub v_scroll: f64,
    pub h_scroll: f64,
    pub time: u32,
}

impl App {
    pub(super) fn widget_output_name(&self, output: Option<&wl_output::WlOutput>) -> Option<String> {
        output
            .and_then(|o| self.output_state.info(o))
            .and_then(|info| info.name)
    }

    pub(super) fn widget_surface_enter(
        &mut self,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) -> bool {
        let Some(instance_id) = self.widgets.surface_to_id.get(&surface.id()).cloned() else {
            return false;
        };
        if let Some(inst) = self.widgets.instances.get_mut(&instance_id) {
            inst.entered_output = Some(output.clone());
        }
        let output_name = self.widget_output_name(Some(output));
        self.widgets
            .send_configure_if_changed(&instance_id, output_name.as_deref(), &self.densities, false);
        true
    }

    pub(super) fn widget_surface_leave(
        &mut self,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) -> bool {
        let Some(instance_id) = self.widgets.surface_to_id.get(&surface.id()).cloned() else {
            return false;
        };
        if let Some(inst) = self.widgets.instances.get_mut(&instance_id)
            && inst.entered_output.as_ref() == Some(output)
        {
            inst.entered_output = None;
        }
        true
    }

    pub(super) fn update_all_widget_densities(&mut self) {
        let ids: Vec<String> = self.widgets.instances.keys().cloned().collect();
        for id in ids {
            let output = self
                .widgets
                .instances
                .get(&id)
                .and_then(|i| i.entered_output.clone());
            let name = self.widget_output_name(output.as_ref());
            self.widgets
                .send_configure_if_changed(&id, name.as_deref(), &self.densities, false);
        }
    }

    pub(super) fn widget_pointer_event(
        &mut self,
        event: &smithay_client_toolkit::seat::pointer::PointerEvent,
        scroll_accum: &mut Option<WidgetScroll>,
    ) -> bool {
        use smithay_client_toolkit::seat::pointer::PointerEventKind;

        let target_id = self.widgets.surface_to_id.get(&event.surface.id()).cloned();
        let active_owner = self
            .widgets
            .pointer_contact
            .as_ref()
            .map(|(id, _)| id.clone());
        if target_id.is_none() && active_owner.is_none() {
            return false;
        }

        match event.kind {
            PointerEventKind::Press { button, time, .. } if button == crate::LEFT_BUTTON => {
                let Some(id) = target_id else {
                    return false;
                };
                self.widgets.pointer_contact = Some((id.clone(), event.position));
                self.send_widget_touch(&id, 0, 0, event.position, time);
                true
            }
            PointerEventKind::Motion { time } => {
                let Some((id, mut pos)) = self.widgets.pointer_contact.clone() else {
                    return target_id.is_some();
                };
                if target_id.as_deref() == Some(id.as_str()) {
                    pos = event.position;
                    self.widgets.pointer_contact = Some((id.clone(), pos));
                }
                self.send_widget_touch(&id, 1, 0, pos, time);
                true
            }
            PointerEventKind::Release { button, time, .. } if button == crate::LEFT_BUTTON => {
                let Some((id, mut pos)) = self.widgets.pointer_contact.take() else {
                    return target_id.is_some();
                };
                if target_id.as_deref() == Some(id.as_str()) {
                    pos = event.position;
                }
                self.send_widget_touch(&id, 2, 0, pos, time);
                true
            }
            PointerEventKind::Axis {
                time,
                horizontal,
                vertical,
                ..
            } => {
                let Some(id) = target_id else {
                    return false;
                };
                let dy = axis_ticks(&vertical);
                let dx = axis_ticks(&horizontal);
                if dy != 0.0 || dx != 0.0 {
                    let entry = scroll_accum.get_or_insert_with(|| WidgetScroll {
                        instance_id: id.clone(),
                        position: event.position,
                        v_scroll: 0.0,
                        h_scroll: 0.0,
                        time,
                    });
                    entry.v_scroll += dy;
                    entry.h_scroll += dx;
                    entry.time = entry.time.max(time);
                }
                true
            }
            _ => target_id.is_some(),
        }
    }

    pub(super) fn send_widget_scroll(
        &mut self,
        instance_id: &str,
        position: (f64, f64),
        v_scroll: f64,
        h_scroll: f64,
        time: u32,
    ) {
        let Some(inst) = self.widgets.instances.get(instance_id) else {
            return;
        };
        let scale = f64::from(inst.scale_120) / f64::from(FRACTIONAL_SCALE_DENOMINATOR);
        let msg = serde_json::json!({
            "type": "scroll",
            "instance_id": instance_id,
            "x": position.0 * scale,
            "y": position.1 * scale,
            "v_scroll": v_scroll,
            "h_scroll": h_scroll,
            "time_ms": time,
        });
        self.widgets.queue_json(&msg, None);
    }

    pub(super) fn widget_touch_down(
        &mut self,
        id: i32,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
        time: u32,
    ) -> bool {
        let Some(instance_id) = self.widgets.surface_to_id.get(&surface.id()).cloned() else {
            return false;
        };
        self.widgets
            .touch_contacts
            .insert(id, (instance_id.clone(), position));
        self.send_widget_touch(&instance_id, 0, id, position, time);
        true
    }

    pub(super) fn widget_touch_motion(&mut self, id: i32, position: (f64, f64), time: u32) -> bool {
        let Some((instance_id, last)) = self.widgets.touch_contacts.get_mut(&id) else {
            return false;
        };
        *last = position;
        let owner = instance_id.clone();
        self.send_widget_touch(&owner, 1, id, position, time);
        true
    }

    pub(super) fn widget_touch_up(&mut self, id: i32, time: u32) -> bool {
        let Some((instance_id, last)) = self.widgets.touch_contacts.remove(&id) else {
            return false;
        };
        self.send_widget_touch(&instance_id, 2, id, last, time);
        true
    }

    pub(super) fn widget_touch_cancel_all(&mut self) {
        let owners: BTreeSet<String> = self
            .widgets
            .touch_contacts
            .values()
            .map(|(id, _)| id.clone())
            .collect();
        self.widgets.touch_contacts.clear();
        for owner in owners {
            self.send_widget_touch(&owner, 3, 0, (0.0, 0.0), 0);
        }
    }

    fn send_widget_touch(
        &mut self,
        instance_id: &str,
        action: u32,
        pointer_id: i32,
        position: (f64, f64),
        time: u32,
    ) {
        let Some(inst) = self.widgets.instances.get(instance_id) else {
            return;
        };
        let scale = f64::from(inst.scale_120) / f64::from(FRACTIONAL_SCALE_DENOMINATOR);
        let msg = serde_json::json!({
            "type": "touch",
            "instance_id": instance_id,
            "action": action,
            "pointer_id": pointer_id,
            "x": position.0 * scale,
            "y": position.1 * scale,
            "time_ms": time,
        });
        self.widgets.queue_json(&msg, None);
    }

    /// Processes all readable widget sockets, factory sockets, frame lanes, and release wakeups.
    pub(super) fn service_widgets(&mut self, qh: &QueueHandle<Self>) -> Result<(), PresenterError> {
        self.accept_widget_guest();
        self.widgets.flush_outbound();
        self.read_widget_guest(qh);
        self.service_widget_factories();
        self.service_widget_lanes(qh)?;
        self.poll_widget_releases()?;
        Ok(())
    }

    /// Handles implicit-sync `wl_buffer.release` for a widget buffer if matched.
    pub(super) fn widget_buffer_released(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
    ) -> Result<bool, PresenterError> {
        for inst in self.widgets.instances.values_mut() {
            let Some(lane) = inst.lane.as_mut() else {
                continue;
            };
            for buf in lane.buffers.values_mut() {
                if &buf.buffer == buffer {
                    buf.sync.released(&buf.planes)?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn accept_widget_guest(&mut self) {
        let accepted = match self.widgets.listener.as_ref().map(SeqPacketListener::accept) {
            Some(Ok(socket)) => Some(socket),
            Some(Err(IpcError::Io(ref e))) if e.kind() == io::ErrorKind::WouldBlock => None,
            Some(Err(error)) => {
                eprintln!("Droidloom widgets accept failed: {error}");
                None
            }
            None => None,
        };
        let Some(socket) = accepted else {
            return;
        };
        if !is_android(&socket, aid::SYSTEM).unwrap_or(false) {
            return;
        }
        if let Err(error) = socket.set_nonblocking(true) {
            eprintln!("Droidloom widgets set_nonblocking failed: {error}");
            return;
        }
        self.widgets.disconnect_guest();
        self.widgets.guest = Some(socket);
        let default_dps = f64::from(self.densities.dpi(None, 120));
        let dps = if default_dps > 0.0 {
            default_dps
        } else {
            density::DEFAULT_DPI_PER_SCALE
        };
        self.widgets.send_hello(dps);

        // Replay all currently placed widget instances to the newly connected guest.
        let ids: Vec<String> = self.widgets.instances.keys().cloned().collect();
        for id in ids {
            let (output, added) = self
                .widgets
                .instances
                .get_mut(&id)
                .map_or((None, false), |i| {
                    let a = std::mem::take(&mut i.added_pending);
                    (i.entered_output.clone(), a)
                });
            let name = self.widget_output_name(output.as_ref());
            self.widgets
                .send_instance_packet(&id, name.as_deref(), &self.densities, added);
        }
        if let Some(authoritative) = self.widgets.instances_done {
            let msg = serde_json::json!({
                "type": "instances_done",
                "authoritative": authoritative,
            });
            self.widgets.queue_json(&msg, None);
        }
    }

    fn read_widget_guest(&mut self, qh: &QueueHandle<Self>) {
        let mut received = Vec::new();
        let mut disconnected = false;
        if let Some(guest) = self.widgets.guest.as_ref() {
            let mut buf = vec![0_u8; MAX_PACKET_BYTES];
            loop {
                match guest.receive_record_into(&mut buf) {
                    Ok(record) => received.push(record.bytes.to_vec()),
                    Err(IpcError::Io(ref e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(IpcError::PeerClosed) => {
                        disconnected = true;
                        break;
                    }
                    Err(error) => {
                        eprintln!("Droidloom widgets guest read failed: {error}");
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for bytes in received {
            self.handle_guest_packet(&bytes, qh);
        }
        if disconnected {
            self.widgets.disconnect_guest();
        }
    }

    fn handle_guest_packet(&mut self, bytes: &[u8], qh: &QueueHandle<Self>) {
        let packet = match serde_json::from_slice::<GuestPacket>(bytes) {
            Ok(p) => p,
            Err(error) => {
                eprintln!("Droidloom widgets ignored malformed guest packet: {error}");
                return;
            }
        };
        match packet {
            GuestPacket::CatalogBegin { generation, count } => {
                self.widgets.catalog_builder = Some(CatalogBuilder {
                    generation,
                    widgets: Vec::with_capacity(count.min(512)),
                    icons: BTreeMap::new(),
                });
            }
            GuestPacket::CatalogIcon {
                generation,
                app_id,
                png_base64,
            } => {
                if let Some(builder) = self.widgets.catalog_builder.as_mut()
                    && builder.generation == generation
                    && valid_app_id(&app_id)
                    && let Ok(raw) = decode_base64(&png_base64)
                    && raw.len() <= MAX_PREVIEW_BYTES
                {
                    builder.icons.insert(app_id, raw);
                }
            }
            GuestPacket::CatalogWidget {
                generation,
                kind,
                app_id,
                app_name,
                label,
                description,
                has_icon,
                in_picker,
                default_width,
                default_height,
                min_width,
                min_height,
                max_width,
                max_height,
                target_cols,
                target_rows,
                resize_axes,
                needs_setup,
                reconfigurable,
                preview_key,
            } => {
                if let Some(builder) = self.widgets.catalog_builder.as_mut()
                    && builder.generation == generation
                    && valid_preview_key(&preview_key)
                {
                    let icon_path = (has_icon && valid_app_id(&app_id))
                        .then(|| format!("icons/{app_id}.png"));
                    builder.widgets.push(ManifestWidget {
                        kind,
                        app_id,
                        app_name,
                        label,
                        description,
                        icon_path,
                        icon_name: None,
                        in_picker,
                        default_width,
                        default_height,
                        min_width,
                        min_height,
                        max_width,
                        max_height,
                        target_cols,
                        target_rows,
                        resize_axes,
                        needs_setup,
                        reconfigurable,
                        preview_key,
                    });
                }
            }
            GuestPacket::CatalogEnd { generation } => {
                self.widgets.finish_catalog(generation);
            }
            GuestPacket::PreviewChunk {
                serial,
                kind,
                preview_key,
                width,
                height,
                seq,
                total,
                data_base64,
            } => {
                self.widgets.handle_preview_chunk(PreviewChunkArgs {
                    serial,
                    kind,
                    preview_key,
                    width,
                    height,
                    seq,
                    total,
                    data_base64,
                });
            }
            GuestPacket::PreviewFailed { serial, kind } => {
                self.widgets.pending_previews.remove(&serial);
                self.widgets.requested_previews.remove(&serial);
                if let Some(source) = &self.widgets.source
                    && !self.widgets.rejected
                {
                    source.preview_failed(serial, kind);
                }
            }
            GuestPacket::WidgetStatus {
                instance_id,
                status,
                time_sensitive,
                reconfigurable,
            } => {
                if let Some(inst) = self.widgets.instances.get(&instance_id) {
                    let wl_status = match status {
                        0 => denial_widget_v1::Status::Loading,
                        1 => denial_widget_v1::Status::Ready,
                        2 => denial_widget_v1::Status::NeedsSetup,
                        3 => denial_widget_v1::Status::Unavailable,
                        4 => denial_widget_v1::Status::Gone,
                        _ => return,
                    };
                    let mut flags = 0_u32;
                    if time_sensitive {
                        flags |= u32::from(denial_widget_v1::StatusFlag::TimeSensitive);
                    }
                    if reconfigurable {
                        flags |= u32::from(denial_widget_v1::StatusFlag::Reconfigurable);
                    }
                    inst.proxy.set_status(wl_status, flags);
                }
            }
            GuestPacket::WidgetGestureRegions {
                instance_id,
                vertical,
                horizontal,
            } => {
                let Some(inst) = self.widgets.instances.get(&instance_id) else {
                    return;
                };
                let inv_scale = f64::from(FRACTIONAL_SCALE_DENOMINATOR) / f64::from(inst.scale_120);
                set_widget_axis_region(
                    &self.compositor,
                    &inst.proxy,
                    denial_widget_v1::Axis::Vertical,
                    &vertical,
                    inv_scale,
                );
                set_widget_axis_region(
                    &self.compositor,
                    &inst.proxy,
                    denial_widget_v1::Axis::Horizontal,
                    &horizontal,
                    inv_scale,
                );
                // Gesture regions are double-buffered on the widget wl_surface.
                inst.surface.commit();
                let _ = qh;
            }
        }
    }

    fn service_widget_factories(&mut self) {
        let mut buf = [0_u8; lane::MAX_PACKET];
        for inst in self.widgets.instances.values_mut() {
            loop {
                match inst.factory_host.receive_record_into(&mut buf) {
                    Ok(record) => match lane::decode_widget_bind(record.bytes, record.descriptors.len()) {
                        Ok(bind) => {
                            let mut fds = record.descriptors.into_iter();
                            let (Some(lane_fd), Some(release_fd)) = (fds.next(), fds.next()) else {
                                continue;
                            };
                            let (Ok(socket), Ok(releases)) = (
                                SeqPacket::from_owned_fd(lane_fd),
                                SeqPacket::from_owned_fd(release_fd),
                            ) else {
                                continue;
                            };
                            if socket.set_nonblocking(true).is_err()
                                || releases.set_nonblocking(true).is_err()
                            {
                                continue;
                            }
                            inst.reset_lane();
                            inst.lane = Some(WidgetLane {
                                generation: bind.generation,
                                socket,
                                releases,
                                buffers: BTreeMap::new(),
                                reads: Vec::new(),
                            });
                        }
                        Err(error) => {
                            eprintln!(
                                "Droidloom widget {} invalid WIDGET_BIND: {error}",
                                inst.instance_id
                            );
                        }
                    },
                    Err(IpcError::Io(ref e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(IpcError::PeerClosed) => break,
                    Err(error) => {
                        eprintln!(
                            "Droidloom widget {} factory read failed: {error}",
                            inst.instance_id
                        );
                        break;
                    }
                }
            }
        }
    }

    fn service_widget_lanes(&mut self, qh: &QueueHandle<Self>) -> Result<(), PresenterError> {
        let ids: Vec<String> = self.widgets.instances.keys().cloned().collect();
        let mut buf = [0_u8; lane::MAX_PACKET];
        for id in ids {
            let mut close_lane = false;
            loop {
                let next_msg = {
                    let Some(inst) = self.widgets.instances.get(&id) else {
                        break;
                    };
                    let Some(lane) = inst.lane.as_ref() else {
                        break;
                    };
                    match lane.socket.receive_record_into(&mut buf) {
                        Ok(record) => match lane::decode(record.bytes, record.descriptors.len()) {
                            Ok(message) => Some((message, record.descriptors)),
                            Err(error) => {
                                eprintln!("Droidloom widget {id} malformed lane record: {error}");
                                close_lane = true;
                                None
                            }
                        },
                        Err(IpcError::Io(ref e)) if e.kind() == io::ErrorKind::WouldBlock => None,
                        Err(IpcError::PeerClosed) => {
                            close_lane = true;
                            None
                        }
                        Err(error) => {
                            eprintln!("Droidloom widget {id} lane read failed: {error}");
                            close_lane = true;
                            None
                        }
                    }
                };
                let Some((message, fds)) = next_msg else {
                    break;
                };
                match message {
                    lane::Message::Register(metadata) => {
                        self.register_widget_buffer(&id, metadata, fds, qh)?;
                    }
                    lane::Message::Frame(frame) => {
                        let acquire = fds.into_iter().next();
                        self.present_widget_frame(&id, frame, acquire.as_ref(), qh)?;
                    }
                    lane::Message::Unregister(buffer_id) => {
                        if let Some(lane) = self
                            .widgets
                            .instances
                            .get_mut(&id)
                            .and_then(|i| i.lane.as_mut())
                        {
                            let in_use = lane.reads.iter().any(|r| r.buffer_id == buffer_id);
                            if in_use {
                                if let Some(b) = lane.buffers.get_mut(&buffer_id) {
                                    b.unregistered = true;
                                }
                            } else {
                                lane.buffers.remove(&buffer_id);
                            }
                        }
                    }
                    lane::Message::Composed { .. } => {}
                }
            }
            if close_lane && let Some(inst) = self.widgets.instances.get_mut(&id) {
                inst.reset_lane();
            }
        }
        Ok(())
    }

    fn register_widget_buffer(
        &mut self,
        instance_id: &str,
        metadata: LaneBuffer,
        fds: Vec<OwnedFd>,
        qh: &QueueHandle<Self>,
    ) -> Result<(), PresenterError> {
        let supported = dmabuf_supported(self.feedback.as_ref(), metadata.fourcc, metadata.modifier);
        if !supported || metadata.width == 0 || metadata.height == 0 {
            return Ok(());
        }
        if metadata.planes.len() != fds.len() {
            return Ok(());
        }
        for (plane, fd) in metadata.planes.iter().zip(&fds) {
            let Some(size) = descriptor_size(fd) else {
                return Ok(());
            };
            if u64::from(plane.offset) >= size {
                return Ok(());
            }
        }
        let already_full = self
            .widgets
            .instances
            .get(instance_id)
            .and_then(|i| i.lane.as_ref())
            .is_none_or(|l| l.buffers.contains_key(&metadata.id) || l.buffers.len() >= MAX_LANE_BUFFERS);
        if already_full {
            return Ok(());
        }

        let params = self.dmabuf_state.create_params(qh)?;
        for (index, (plane, fd)) in metadata.planes.iter().zip(&fds).enumerate() {
            let Ok(idx) = u32::try_from(index) else {
                return Ok(());
            };
            params.add(fd.as_fd(), idx, plane.offset, plane.stride, metadata.modifier);
        }
        let Ok(w) = i32::try_from(metadata.width) else {
            return Ok(());
        };
        let Ok(h) = i32::try_from(metadata.height) else {
            return Ok(());
        };
        let (buffer, _proxy) = params.create_immed(
            w,
            h,
            metadata.fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
            qh,
        );
        let sync = create_buffer_sync(&self.syncobj, self.sync_manager.as_ref(), qh)?;
        let planes = if self.sync_manager.is_some() {
            Vec::new()
        } else {
            fds
        };
        if let Some(lane) = self
            .widgets
            .instances
            .get_mut(instance_id)
            .and_then(|i| i.lane.as_mut())
        {
            lane.buffers.insert(
                metadata.id,
                WidgetBuffer {
                    metadata,
                    buffer,
                    sync,
                    planes,
                    unregistered: false,
                },
            );
        }
        Ok(())
    }

    fn present_widget_frame(
        &mut self,
        instance_id: &str,
        frame: lane::Frame,
        acquire: Option<&OwnedFd>,
        qh: &QueueHandle<Self>,
    ) -> Result<(), PresenterError> {
        let Some(inst) = self.widgets.instances.get_mut(instance_id) else {
            return Ok(());
        };
        let Some(lane) = inst.lane.as_mut() else {
            return Ok(());
        };
        let Some(buf) = lane.buffers.get_mut(&frame.buffer) else {
            let fences: Vec<_> = acquire.into_iter().map(AsFd::as_fd).collect();
            let _ = lane.releases.send_record(
                &lane::release(frame.buffer, frame.frame, acquire.is_some(), false),
                &fences,
            );
            return Ok(());
        };

        let buf_w = buf.metadata.width;
        let buf_h = buf.metadata.height;
        let acquire_point = buf.sync.next_point + 1;
        let release_point = acquire_point + 1;

        if let Some(fd) = acquire {
            buf.sync
                .timeline
                .import_acquire_fence(acquire_point, fd.as_fd())?;
        } else {
            buf.sync.timeline.signal_acquire(acquire_point)?;
        }
        buf.sync.next_point = release_point;
        buf.sync.arm_release_wakeup(release_point)?;

        if let (Some(manager), Some(proxy)) = (&self.sync_manager, &buf.sync.proxy) {
            let sync_surface = inst
                .sync_surface
                .get_or_insert_with(|| manager.get_surface(&inst.surface, qh, ()));
            let (hi, lo) = split_point(acquire_point);
            sync_surface.set_acquire_point(proxy, hi, lo);
            let (hi, lo) = split_point(release_point);
            sync_surface.set_release_point(proxy, hi, lo);
        } else {
            if let Some(fd) = acquire {
                droidloom_syncobj::dmabuf::attach_write_fence(&buf.planes, fd.as_fd())?;
            }
            buf.sync.release_due = Some(release_point);
        }

        // Acknowledge any pending configure serial whose current scaled physical size
        // matches this incoming frame (within 1 px rounding tolerance on fractional scales).
        let scale_120 = inst.scale_120;
        if let Some(pos) = inst.pending_configures.iter().rposition(|&(_, lw, lh)| {
            let pw = scale_logical(lw, scale_120);
            let ph = scale_logical(lh, scale_120);
            pw == buf_w && ph == buf_h
        }) {
            let serial = inst.pending_configures[pos].0;
            inst.pending_configures.drain(..=pos);
            inst.proxy.ack_configure(serial);
        } else if let Some(&(serial, lw, lh)) = inst.pending_configures.back()
            && inst.live
        {
            let pw = scale_logical(lw, scale_120);
            let ph = scale_logical(lh, scale_120);
            if pw.abs_diff(buf_w) <= 1 && ph.abs_diff(buf_h) <= 1 {
                inst.pending_configures.clear();
                inst.proxy.ack_configure(serial);
            }
        }

        let (dst_w, dst_h) = inst.logical_size;
        if dst_w > 0 && dst_h > 0 {
            inst.viewport
                .set_destination(i32::try_from(dst_w).unwrap_or(1), i32::try_from(dst_h).unwrap_or(1));
        }
        inst.surface.attach(Some(&buf.buffer), 0, 0);
        if let Some([x, y, w, h]) = frame.damage {
            inst.surface.damage_buffer(
                i32::try_from(x).unwrap_or(0),
                i32::try_from(y).unwrap_or(0),
                i32::try_from(w).unwrap_or(i32::MAX),
                i32::try_from(h).unwrap_or(i32::MAX),
            );
        } else {
            inst.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        }
        inst.surface.commit();

        lane.reads.push(WidgetRead {
            buffer_id: frame.buffer,
            frame: frame.frame,
            point: release_point,
            fence_sent: false,
        });
        Ok(())
    }

    fn poll_widget_releases(&mut self) -> Result<(), PresenterError> {
        for inst in self.widgets.instances.values_mut() {
            let Some(lane) = inst.lane.as_mut() else {
                continue;
            };
            // Drain release eventfds first so edge-triggered wakeups don't spin poll().
            for buf in lane.buffers.values() {
                if let Some(event) = buf.sync.release_wakeup.as_ref() {
                    let mut counter = 0_u64;
                    // SAFETY: reading one u64 from an owned non-blocking eventfd.
                    let _ = unsafe {
                        libc::read(
                            event.as_raw_fd(),
                            (&raw mut counter).cast(),
                            std::mem::size_of::<u64>(),
                        )
                    };
                }
            }
            let mut idx = 0;
            while idx < lane.reads.len() {
                let (buffer_id, frame, point, fence_sent) = (
                    lane.reads[idx].buffer_id,
                    lane.reads[idx].frame,
                    lane.reads[idx].point,
                    lane.reads[idx].fence_sent,
                );
                let Some(buf) = lane.buffers.get_mut(&buffer_id) else {
                    lane.reads.swap_remove(idx);
                    continue;
                };
                let ended = buf.sync.timeline.signalled_point()? >= point;
                if !fence_sent {
                    if let Some(fence) = buf.sync.timeline.try_export_release_fence(point)? {
                        let _ = lane.releases.send_record(
                            &lane::release(buffer_id, frame, true, true),
                            &[fence.as_fd()],
                        );
                        lane.reads[idx].fence_sent = true;
                    } else if ended {
                        let _ = lane
                            .releases
                            .send_record(&lane::release(buffer_id, frame, false, true), &[]);
                        lane.reads[idx].fence_sent = true;
                    }
                }
                if ended {
                    lane.reads.swap_remove(idx);
                    if buf.unregistered && !lane.reads.iter().any(|r| r.buffer_id == buffer_id) {
                        lane.buffers.remove(&buffer_id);
                    }
                } else {
                    idx += 1;
                }
            }
        }
        Ok(())
    }
}

impl Dispatch<DenialWidgetSourceV1, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &DenialWidgetSourceV1,
        event: denial_widget_source_v1::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if state.widgets.source.as_ref() != Some(proxy) {
            return;
        }
        match event {
            denial_widget_source_v1::Event::Rejected { reason } => {
                eprintln!("Droidloom widget source rejected non-fatally: {reason:?}");
                state.widgets.rejected = true;
                if let Some(src) = state.widgets.source.take() {
                    src.destroy();
                }
            }
            denial_widget_source_v1::Event::Instance {
                id,
                instance_id,
                kind,
                sizes,
                flags,
                activation_token,
            } => {
                let parsed_sizes = decode_sizes_array(&sizes);
                let added = (flags & u32::from(denial_widget_source_v1::InstanceFlag::Added)) != 0;
                let provider_package = parse_provider_package(&kind);
                if !activation_token.is_empty()
                    && let Some(pkg) = provider_package.as_deref()
                {
                    state.activation.grant_host(pkg, activation_token);
                }

                // Superseding an existing instance_id: destroy the old inert widget object
                // and re-attach the SAME wl_surface (never pool across different instance_ids).
                if let Some(existing) = state.widgets.instances.get_mut(&instance_id) {
                    existing.proxy.destroy();
                    existing.proxy = id;
                    existing.kind = kind;
                    existing.provider_package = provider_package;
                    if !parsed_sizes.is_empty() {
                        existing.sizes_logical = parsed_sizes;
                    }
                    existing.pending_configures.clear();
                    existing.proxy.attach_surface(&existing.surface);
                    existing.surface.commit();
                    existing.added_pending |= added;
                } else {
                    let Ok((factory_host, factory_guest)) = SeqPacket::pair() else {
                        eprintln!("Droidloom failed to create widget factory socketpair");
                        id.destroy();
                        return;
                    };
                    if factory_host.set_nonblocking(true).is_err() {
                        id.destroy();
                        return;
                    }
                    let token = state.widgets.next_token();
                    let surface = state.compositor.create_surface(qh);
                    let viewport = state.viewporter.get_viewport(&surface, qh, ());
                    let fractional_scale = state.fractional_scale_manager.get_fractional_scale(
                        &surface,
                        qh,
                        WidgetScaleTag(instance_id.clone()),
                    );
                    id.attach_surface(&surface);
                    surface.commit();
                    state
                        .widgets
                        .surface_to_id
                        .insert(surface.id(), instance_id.clone());
                    let initial_logical = parsed_sizes.first().copied().unwrap_or((0, 0));
                    let guest_fd = factory_guest.as_fd().try_clone_to_owned().ok();
                    state.widgets.instances.insert(
                        instance_id.clone(),
                        WidgetInstance {
                            instance_id: instance_id.clone(),
                            token,
                            kind,
                            provider_package,
                            proxy: id,
                            surface,
                            viewport,
                            fractional_scale,
                            sync_surface: None,
                            entered_output: None,
                            scale_120: FRACTIONAL_SCALE_DENOMINATOR,
                            logical_size: initial_logical,
                            pending_configures: VecDeque::new(),
                            sizes_logical: parsed_sizes,
                            live: false,
                            on_light_bg: false,
                            added_pending: added,
                            factory_host,
                            factory_guest_fd: guest_fd,
                            lane: None,
                            last_dpi: 0,
                            last_sent_px: (0, 0),
                        },
                    );
                }

                if state.widgets.guest.is_some() {
                    let output = state
                        .widgets
                        .instances
                        .get_mut(&instance_id)
                        .and_then(|i| {
                            i.added_pending = false;
                            i.entered_output.clone()
                        });
                    let name = state.widget_output_name(output.as_ref());
                    state.widgets.send_instance_packet(
                        &instance_id,
                        name.as_deref(),
                        &state.densities,
                        added,
                    );
                }
            }
            denial_widget_source_v1::Event::InstancesDone { authoritative } => {
                let auth = authoritative != 0;
                state.widgets.instances_done = Some(auth);
                let msg = serde_json::json!({
                    "type": "instances_done",
                    "authoritative": auth,
                });
                state.widgets.queue_json(&msg, None);
            }
            denial_widget_source_v1::Event::RequestPreview {
                serial,
                kind,
                width,
                height,
                scale_120,
            } => {
                if state.widgets.guest.is_none() {
                    proxy.preview_failed(serial, kind);
                    return;
                }
                let safe_scale = scale_120.max(1);
                let configured = state.densities.dpi(None, safe_scale);
                let dpi = if configured > 0 {
                    configured
                } else {
                    default_dpi(safe_scale)
                };
                let render_w = ((u64::from(width) * u64::from(safe_scale) + 60) / 120)
                    .clamp(16, 1024) as u32;
                let render_h = ((u64::from(height) * u64::from(safe_scale) + 60) / 120)
                    .clamp(16, 1024) as u32;
                let w_dp = f64::from(render_w) * (160.0 / f64::from(dpi));
                let h_dp = f64::from(render_h) * (160.0 / f64::from(dpi));
                state.widgets.requested_previews.insert(serial, (width, height));
                let msg = serde_json::json!({
                    "type": "request_preview",
                    "serial": serial,
                    "kind": kind,
                    "width_px": render_w,
                    "height_px": render_h,
                    "dpi": dpi,
                    "width_dp": w_dp,
                    "height_dp": h_dp,
                });
                state.widgets.queue_json(&msg, None);
            }
            denial_widget_source_v1::Event::RefreshCatalog => {
                let default_dps = f64::from(state.densities.dpi(None, 120));
                let dps = if default_dps > 0.0 {
                    default_dps
                } else {
                    density::DEFAULT_DPI_PER_SCALE
                };
                let msg = serde_json::json!({
                    "type": "refresh_catalog",
                    "dpi_per_scale": dps,
                });
                state.widgets.queue_json(&msg, None);
            }
        }
    }

    wayland_client::event_created_child!(App, DenialWidgetSourceV1, [
        denial_widget_source_v1::EVT_INSTANCE_OPCODE => (DenialWidgetV1, WidgetTag),
    ]);
}

impl Dispatch<DenialWidgetV1, WidgetTag> for App {
    fn event(
        state: &mut Self,
        proxy: &DenialWidgetV1,
        event: denial_widget_v1::Event,
        _data: &WidgetTag,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(instance_id) = state
            .widgets
            .instances
            .iter()
            .find_map(|(id, inst)| (&inst.proxy == proxy).then(|| id.clone()))
        else {
            return;
        };
        match event {
            denial_widget_v1::Event::Configure {
                serial,
                width,
                height,
                ..
            } => {
                let output = {
                    let Some(inst) = state.widgets.instances.get_mut(&instance_id) else {
                        return;
                    };
                    inst.logical_size = (width, height);
                    while inst.pending_configures.len() >= MAX_PENDING_CONFIGURES {
                        inst.pending_configures.pop_front();
                    }
                    inst.pending_configures.push_back((serial, width, height));
                    inst.entered_output.clone()
                };
                let name = state.widget_output_name(output.as_ref());
                state.widgets.send_configure_if_changed(
                    &instance_id,
                    name.as_deref(),
                    &state.densities,
                    true,
                );
            }
            denial_widget_v1::Event::Sizes { sizes } => {
                let parsed = decode_sizes_array(&sizes);
                let output = {
                    let Some(inst) = state.widgets.instances.get_mut(&instance_id) else {
                        return;
                    };
                    inst.sizes_logical = parsed;
                    inst.entered_output.clone()
                };
                let name = state.widget_output_name(output.as_ref());
                if let Some(inst) = state.widgets.instances.get(&instance_id) {
                    let sizes_dp = inst.sizes_dp(name.as_deref(), &state.densities);
                    let msg = serde_json::json!({
                        "type": "sizes",
                        "instance_id": instance_id,
                        "sizes_dp": sizes_dp,
                    });
                    state.widgets.queue_json(&msg, None);
                }
            }
            denial_widget_v1::Event::State { state: next } => {
                let live = matches!(next, WEnum::Value(denial_widget_v1::State::Live));
                if let Some(inst) = state.widgets.instances.get_mut(&instance_id) {
                    inst.live = live;
                }
                if !live {
                    state.widgets.clear_contacts_for_instance(&instance_id);
                }
                let msg = serde_json::json!({
                    "type": "state",
                    "instance_id": instance_id,
                    "live": live,
                });
                state.widgets.queue_json(&msg, None);
            }
            denial_widget_v1::Event::Appearance { flags } => {
                let on_light_bg =
                    (flags & u32::from(denial_widget_v1::AppearanceFlag::OnLightBackground)) != 0;
                if let Some(inst) = state.widgets.instances.get_mut(&instance_id) {
                    inst.on_light_bg = on_light_bg;
                }
                let msg = serde_json::json!({
                    "type": "appearance",
                    "instance_id": instance_id,
                    "on_light_bg": on_light_bg,
                });
                state.widgets.queue_json(&msg, None);
            }
            denial_widget_v1::Event::CancelTouch => {
                state.widgets.clear_contacts_for_instance(&instance_id);
                state.send_widget_touch(&instance_id, 3, 0, (0.0, 0.0), 0);
            }
            denial_widget_v1::Event::Reconfigure { activation_token } => {
                if !activation_token.is_empty()
                    && let Some(pkg) = state
                        .widgets
                        .instances
                        .get(&instance_id)
                        .and_then(|i| i.provider_package.as_deref())
                {
                    state.activation.grant_host(pkg, activation_token);
                }
                let msg = serde_json::json!({
                    "type": "reconfigure",
                    "instance_id": instance_id,
                });
                state.widgets.queue_json(&msg, None);
            }
            denial_widget_v1::Event::Removed => {
                state.widgets.clear_contacts_for_instance(&instance_id);
                if let Some(inst) = state.widgets.instances.remove(&instance_id) {
                    state.widgets.surface_to_id.remove(&inst.surface.id());
                    inst.destroy_wayland();
                }
                let msg = serde_json::json!({
                    "type": "removed",
                    "instance_id": instance_id,
                });
                state.widgets.queue_json(&msg, None);
            }
        }
    }
}

impl Dispatch<WpFractionalScaleV1, WidgetScaleTag> for App {
    fn event(
        state: &mut Self,
        _proxy: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        tag: &WidgetScaleTag,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let wp_fractional_scale_v1::Event::PreferredScale { scale } = event else {
            return;
        };
        if scale == 0 {
            return;
        }
        let output = {
            let Some(inst) = state.widgets.instances.get_mut(&tag.0) else {
                return;
            };
            if inst.scale_120 == scale {
                return;
            }
            inst.scale_120 = scale;
            inst.entered_output.clone()
        };
        let name = state.widget_output_name(output.as_ref());
        state.widgets
            .send_configure_if_changed(&tag.0, name.as_deref(), &state.densities, false);
    }
}

fn ipc_to_io(error: IpcError) -> io::Error {
    match error {
        IpcError::Io(e) => e,
        other => io::Error::other(other.to_string()),
    }
}

fn scale_logical(logical: u32, scale_120: u32) -> u32 {
    if logical == 0 {
        return 0;
    }
    let scaled = (u64::from(logical) * u64::from(scale_120.max(1)) + 60) / 120;
    u32::try_from(scaled.max(1)).unwrap_or(u32::MAX)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn default_dpi(scale_120: u32) -> u32 {
    let raw = (density::DEFAULT_DPI_PER_SCALE * f64::from(scale_120.max(1)) / 120.0).round();
    (raw as u32).clamp(120, 960)
}

fn dp_per_logical_px(dpi: u32, scale_120: u32) -> f64 {
    let scale = f64::from(scale_120.max(1)) / f64::from(FRACTIONAL_SCALE_DENOMINATOR);
    scale * (160.0 / f64::from(dpi.max(72)))
}

fn decode_sizes_array(bytes: &[u8]) -> Vec<(u32, u32)> {
    bytes
        .chunks_exact(8)
        .map(|chunk| {
            let w = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let h = u32::from_ne_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            (w, h)
        })
        .collect()
}

fn parse_provider_package(kind: &str) -> Option<String> {
    let rest = kind.strip_prefix("0:")?;
    let pkg = rest.split('/').next()?;
    valid_app_id(pkg).then(|| pkg.to_owned())
}

fn valid_app_id(app_id: &str) -> bool {
    !app_id.is_empty()
        && app_id.len() <= 192
        && !app_id.contains("..")
        && app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_preview_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn axis_ticks(scroll: &smithay_client_toolkit::seat::pointer::AxisScroll) -> f64 {
    if scroll.discrete != 0 {
        -f64::from(scroll.discrete)
    } else if scroll.absolute != 0.0 {
        -(scroll.absolute / 15.0)
    } else {
        0.0
    }
}

fn set_widget_axis_region(
    compositor: &smithay_client_toolkit::compositor::CompositorState,
    proxy: &DenialWidgetV1,
    axis: denial_widget_v1::Axis,
    rects_px: &[[i32; 4]],
    inv_scale: f64,
) {
    if rects_px.is_empty() {
        proxy.set_gesture_regions(axis, None);
        return;
    }
    let Ok(region) = Region::new(compositor) else {
        return;
    };
    let mut added = false;
    for &[x, y, w, h] in rects_px {
        if w <= 0 || h <= 0 {
            continue;
        }
        #[allow(clippy::cast_possible_truncation)]
        let lx = (f64::from(x) * inv_scale).floor() as i32;
        #[allow(clippy::cast_possible_truncation)]
        let ly = (f64::from(y) * inv_scale).floor() as i32;
        #[allow(clippy::cast_possible_truncation)]
        let lw = (f64::from(w) * inv_scale).ceil().max(1.0) as i32;
        #[allow(clippy::cast_possible_truncation)]
        let lh = (f64::from(h) * inv_scale).ceil().max(1.0) as i32;
        region.add(lx, ly, lw, lh);
        added = true;
    }
    if added {
        proxy.set_gesture_regions(axis, Some(region.wl_region()));
    } else {
        proxy.set_gesture_regions(axis, None);
    }
}

fn dmabuf_supported(feedback: Option<&DmabufFeedback>, fourcc: u32, modifier: u64) -> bool {
    feedback.is_none_or(|f| {
        f.tranches()
            .iter()
            .flat_map(|t| t.formats.iter())
            .filter_map(|i| f.format_table().get(*i as usize))
            .any(|entry| entry.format == fourcc && entry.modifier == modifier)
    })
}

fn create_buffer_sync(
    syncobj: &SyncobjDevice,
    sync_manager: Option<&WpLinuxDrmSyncobjManagerV1>,
    qh: &QueueHandle<App>,
) -> Result<BufferSync, PresenterError> {
    let timeline = WaylandTimeline::create(syncobj)?;
    let proxy = match sync_manager {
        Some(manager) => {
            Some(manager.import_timeline(timeline.export_descriptor()?.as_fd(), qh, ()))
        }
        None => None,
    };
    // SAFETY: eventfd creates a fresh owned non-blocking descriptor without pointers.
    let event = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if event < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(BufferSync {
        timeline,
        proxy,
        next_point: 0,
        // SAFETY: eventfd succeeded and transferred descriptor ownership once.
        release_wakeup: Some(unsafe { OwnedFd::from_raw_fd(event) }),
        release_due: None,
    })
}

fn descriptor_size(fd: &OwnedFd) -> Option<u64> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat writes only into `stat` for a live owned descriptor.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: fstat returned 0 so `stat` is initialized.
    u64::try_from(unsafe { stat.assume_init() }.st_size).ok()
}

fn resolve_widget_dirs(
    xdg_data_home: Option<OsString>,
    xdg_cache_home: Option<OsString>,
    home: Option<OsString>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let home_dir = home.map(PathBuf::from).filter(|p| p.is_absolute());
    let data_root = xdg_data_home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home_dir.as_ref().map(|h| h.join(".local/share")));
    let cache_root = xdg_cache_home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home_dir.as_ref().map(|h| h.join(".cache")));
    (
        data_root.map(|r| r.join("denial/widget-providers").join(PROVIDER_ID)),
        cache_root.map(|r| r.join("denial/widget-previews").join(PROVIDER_ID)),
    )
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_file_atomic_0600(dir: &Path, filename: &str, bytes: &[u8]) -> io::Result<()> {
    ensure_private_dir(dir)?;
    let target = dir.join(filename);
    let tmp_name = format!(".{filename}.tmp.{}", std::process::id());
    let tmp_path = dir.join(&tmp_name);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, &target)?;
    Ok(())
}

fn write_catalog_atomic(dir: &Path, builder: CatalogBuilder) -> io::Result<()> {
    ensure_private_dir(dir)?;
    let icons_dir = dir.join("icons");
    ensure_private_dir(&icons_dir)?;

    let mut valid_icon_files = BTreeSet::new();
    for (app_id, png) in &builder.icons {
        let fname = format!("{app_id}.png");
        write_file_atomic_0600(&icons_dir, &fname, png)?;
        valid_icon_files.insert(fname);
    }

    // Prune stale icon files no longer referenced by any installed provider.
    if let Ok(entries) = fs::read_dir(&icons_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.ends_with(".png")
                && !valid_icon_files.contains(name)
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    let manifest = ManifestFile {
        version: 1,
        provider: PROVIDER_ID,
        generation: builder.generation,
        widgets: builder.widgets,
    };
    let json = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    write_file_atomic_0600(dir, "manifest.json", &json)?;
    Ok(())
}

fn write_preview_atomic(
    cache_dir: &Path,
    preview_key: &str,
    width: u32,
    height: u32,
    png: &[u8],
) -> io::Result<()> {
    let filename = format!("{preview_key}-{width}x{height}.png");
    write_file_atomic_0600(cache_dir, &filename, png)
}

fn decode_base64(input: &str) -> Result<Vec<u8>, ()> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = b64_val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = b64_val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return Err(());
        }
    }
    Ok(out)
}

const fn b64_val(b: u8) -> Result<u8, ()> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_native_endian_sizes_pairs() {
        let mut raw = Vec::new();
        for n in [240_u32, 120, 320, 160] {
            raw.extend_from_slice(&n.to_ne_bytes());
        }
        assert_eq!(decode_sizes_array(&raw), vec![(240, 120), (320, 160)]);
    }

    #[test]
    fn parses_provider_package_from_kind() {
        assert_eq!(
            parse_provider_package("0:com.example.weather/.WidgetProvider").as_deref(),
            Some("com.example.weather")
        );
        assert_eq!(parse_provider_package("0:../escape/.Widget"), None);
        assert_eq!(parse_provider_package("bad"), None);
    }

    #[test]
    fn base64_decoder_round_trips_and_rejects_malformed() {
        assert_eq!(decode_base64("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(decode_base64("YWJj").unwrap(), b"abc");
        assert_eq!(decode_base64("YQ==").unwrap(), b"a");
        assert!(decode_base64("bad").is_err());
        assert!(decode_base64("A=AA").is_err());
    }

    #[test]
    fn writes_manifest_and_preview_atomically_with_0600_mode() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let cache_dir = dir.path().join("cache");

        let mut icons = BTreeMap::new();
        icons.insert("com.example.app".into(), vec![137, 80, 78, 71]);
        let builder = CatalogBuilder {
            generation: 7,
            widgets: vec![ManifestWidget {
                kind: "0:com.example.app/.ClockWidget".into(),
                app_id: "com.example.app".into(),
                app_name: "Clock".into(),
                label: "Digital Clock".into(),
                description: String::new(),
                icon_path: Some("icons/com.example.app.png".into()),
                icon_name: None,
                in_picker: true,
                default_width: 240,
                default_height: 120,
                min_width: 120,
                min_height: 120,
                max_width: 0,
                max_height: 0,
                target_cols: 2,
                target_rows: 1,
                resize_axes: 3,
                needs_setup: false,
                reconfigurable: false,
                preview_key: "abc123_def".into(),
            }],
            icons,
        };
        write_catalog_atomic(&data_dir, builder).unwrap();
        let manifest_path = data_dir.join("manifest.json");
        let mode = fs::metadata(&manifest_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let parsed: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(parsed["provider"], "droidloom");
        assert_eq!(parsed["generation"], 7);
        assert_eq!(parsed["widgets"][0]["icon_path"], "icons/com.example.app.png");

        write_preview_atomic(&cache_dir, "abc123_def", 480, 240, b"\x89PNG").unwrap();
        let preview_path = cache_dir.join("abc123_def-480x240.png");
        let pmode = fs::metadata(&preview_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(pmode, 0o600);
    }

    #[test]
    fn scale_and_dpi_math_matches_denial_logical_units() {
        assert_eq!(scale_logical(240, 240), 480);
        assert_eq!(scale_logical(240, 180), 360);
        assert_eq!(default_dpi(240), 460);
        // At scale 2.0 (240/120) and 460 dpi, 1 logical px = 2 * 160 / 460 = 160/230 dp.
        let dp_per_log = dp_per_logical_px(460, 240);
        assert!((dp_per_log - (160.0 / 230.0)).abs() < 1e-6);
    }
}
