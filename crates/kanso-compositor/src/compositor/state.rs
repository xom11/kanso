use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kanso_config::{load_and_validate, AutostartCommand, LaunchMode, ValidatedConfig};
use kanso_core::{
    pixel_grid_configure_rect, ConnectorSnapshot, DecorationMode, Edge, LogicalRect, OutputId,
    OutputMode, OutputPolicyEngine, PowerAction, PowerEvent, SnapTarget, StackingManager, WindowId,
    WindowState, WorkspaceId,
};
use kanso_ipc::{
    Event, OutputInfo, Request, Response, WindowInfo, WorkspaceInfo, PROTOCOL_VERSION,
};
use smithay::backend::input::{InputTime, TabletToolDescriptor};
use smithay::backend::renderer::utils::{on_commit_buffer_handler, RendererSurfaceStateUserData};
use smithay::delegate_dispatch2;
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output, LayerSurface,
    PopupGrab, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
    Space, Window, WindowSurfaceType,
};
use smithay::input::keyboard::{KeymapFile, LedState, XkbConfig};
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus, Focus, PointerHandle};
use smithay::input::tablet::TabletSeatHandler;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Output, Subpixel};
use smithay::reexports::calloop::channel::Event as ChannelEvent;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{
    ClientData, ClientId, DisconnectReason, GlobalId, ObjectId,
};
use smithay::reexports::wayland_server::protocol::{
    wl_buffer::WlBuffer, wl_output, wl_seat, wl_surface::WlSurface,
};
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, Resource};
use smithay::utils::{
    Clock, IsAlive, Logical, Monotonic, Point, Rectangle, Serial, Size, SERIAL_COUNTER,
};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    add_blocker, add_pre_commit_hook, get_parent, with_states, BufferAssignment,
    CompositorClientState, CompositorHandler, CompositorState, SubsurfaceCachedState,
    SurfaceAttributes,
};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::drm_syncobj::DrmSyncobjCachedState;
use smithay::wayland::fixes::FixesState;
use smithay::wayland::foreign_toplevel_list::{
    ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
};
use smithay::wayland::fractional_scale::{
    with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState,
};
use smithay::wayland::idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState};
use smithay::wayland::idle_notify::{IdleNotifierHandler, IdleNotifierState};
use smithay::wayland::input_method::{
    InputMethodHandler, InputMethodManagerState, InputMethodSeat, PopupSurface as ImPopupSurface,
};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{
    with_pointer_constraint, ConstraintRemove, PointerConstraint, PointerConstraintsHandler,
    PointerConstraintsState,
};
use smithay::wayland::pointer_gestures::PointerGesturesState;
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::security_context::{
    SecurityContext, SecurityContextHandler, SecurityContextListenerSource, SecurityContextState,
};
use smithay::wayland::selection::data_device::{
    clear_data_device_selection, set_data_device_focus, DataDeviceHandler, DataDeviceState,
    WaylandDndGrabHandler,
};
use smithay::wayland::selection::ext_data_control::{
    DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
};
use smithay::wayland::selection::primary_selection::{
    clear_primary_selection, set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::selection::wlr_data_control::{
    DataControlHandler as WlrDataControlHandler, DataControlState as WlrDataControlState,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::wayland::session_lock::{
    LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
};
use smithay::wayland::shell::wlr_layer::{
    KeyboardInteractivity, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData,
    WlrLayerShellHandler, WlrLayerShellState,
};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    Configure, PopupSurface, PositionerState, ToplevelStateSet, ToplevelSurface, XdgShellHandler,
    XdgShellState, XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::text_input::{TextInputActivation, TextInputManagerState, TextInputSeat};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState;
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};
use tracing::{debug, info, warn};

use super::backend::BackendOps;
use super::focus::FocusTarget;
use super::foreign_toplevel::{WlrForeignToplevelHandler, WlrForeignToplevelManagerState};
use super::input::KeymapOwner;
use super::ipc_server::IpcServerState;
use super::keybinds::KeybindTracker;
use super::launcher::{AppLauncher, LaunchOutcome};
use super::logind::{run_before_wake_hook, LogindBridge, LogindEvent};
use super::power::PowerManager;
use super::screencopy::{ScreencopyHandler, ScreencopyManagerState};
use super::session::SessionGuard;
use super::util::{
    convert_decoration_mode, convert_mru_scope, convert_output_mode, convert_scale_rules,
    convert_window_rules, expand_path, lock_or_recover, output_mode_name, parse_edge_str,
    parse_launch_mode_str, parse_output_mode_str, spawn_command, spawn_shell, SpawnEnv,
};
use super::virtual_pointer::VirtualPointerManagerState;
use super::watcher::ConfigWatcher;
use super::xwayland::XwaylandSupervisor;

/// Per-client Wayland state attached to each connected client.
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    pub security_context: Option<SecurityContext>,
    pub is_xwayland: bool,
}

impl ClientState {
    /// Create client state for a sandboxed client connected through `wp_security_context_v1`.
    pub fn sandboxed(security_context: SecurityContext) -> Self {
        Self {
            compositor_state: CompositorClientState::default(),
            security_context: Some(security_context),
            is_xwayland: false,
        }
    }

    /// Create client state for the Xwayland bridge client.
    #[allow(dead_code)]
    pub fn xwayland() -> Self {
        Self {
            compositor_state: CompositorClientState::default(),
            security_context: None,
            is_xwayland: true,
        }
    }

    /// Returns `true` if this client belongs to a sandboxed or Xwayland security boundary.
    pub fn is_restricted(&self) -> bool {
        self.security_context.is_some() || self.is_xwayland
    }
}

/// Global visibility filter restricting privileged protocols to unsandboxed host clients.
pub fn client_is_unrestricted(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .map(|d| !d.is_restricted())
        .unwrap_or(false)
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// Drag-and-drop cursor icon surface.
#[derive(Debug)]
pub struct DndIcon {
    pub surface: WlSurface,
    pub offset: Point<i32, Logical>,
}

/// Output metadata tracked alongside Smithay's [`Output`].
#[derive(Debug)]
pub struct ManagedOutput {
    pub output: Output,
    pub global: Option<GlobalId>,
    pub enabled: bool,
    pub dpms_on: bool,
    pub is_internal: bool,
    pub snapshot: ConnectorSnapshot,
    pub lock_surface: Option<LockSurface>,
}

/// Tracked mapped window bridged between [`StackingManager`] and Smithay [`Window`].
#[derive(Debug)]
pub struct ManagedWindow {
    pub id: WindowId,
    pub window: Window,
    pub toplevel: ToplevelSurface,
    pub ext_foreign_handle: Option<ForeignToplevelHandle>,
    pub is_xwayland: bool,
}

#[derive(Debug)]
pub struct PendingToplevel {
    pub toplevel: ToplevelSurface,
    pub requested_decoration: Option<zxdg_toplevel_decoration_v1::Mode>,
    pub initial_maximize: Option<Option<Output>>,
    pub initial_fullscreen: Option<Option<Output>>,
    pub initial_minimize: bool,
}

/// Active grabbed popup chain tracked alongside seat grabs.
pub struct PopupGrabState<B: BackendOps + 'static> {
    pub root: WlSurface,
    pub grab: PopupGrab<KansoState<B>>,
    pub has_keyboard_grab: bool,
}

struct ImPopupParentBounds {
    output_geo: Rectangle<i32, Logical>,
    surface_origin: Point<i32, Logical>,
    sub_offset: Point<i32, Logical>,
}

/// Central compositor state parameterized over [`BackendOps`].
pub struct KansoState<B: BackendOps + 'static> {
    pub backend: B,
    pub display_handle: DisplayHandle,
    pub handle: LoopHandle<'static, Self>,
    pub clock: Clock<Monotonic>,
    pub running: bool,
    pub socket_name: String,

    pub wm: StackingManager,
    pub config: ValidatedConfig,
    pub config_path: Option<PathBuf>,
    pub output_mode: OutputMode,
    pub lid_closed: bool,
    pub power: PowerManager,
    pub ipc: IpcServerState,
    pub watcher: Option<ConfigWatcher>,
    pub reload_debounce_token: Option<RegistrationToken>,
    pub hotplug_debounce_token: Option<RegistrationToken>,
    pub logind: Option<LogindBridge>,
    pub launcher: AppLauncher,
    pub xwayland: Option<XwaylandSupervisor>,
    pub session_guard: Option<SessionGuard>,

    pub space: Space<Window>,
    pub popups: PopupManager,
    pub outputs: Vec<ManagedOutput>,
    pub windows: HashMap<WindowId, ManagedWindow>,
    pub surface_to_window: HashMap<ObjectId, WindowId>,
    pub pending_toplevels: HashMap<ObjectId, PendingToplevel>,

    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub seat_state: SeatState<Self>,
    pub output_manager_state: OutputManagerState,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub wlr_data_control_state: WlrDataControlState,
    pub ext_data_control_state: ExtDataControlState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub layer_shell_state: WlrLayerShellState,
    pub fractional_scale_manager_state: FractionalScaleManagerState,
    pub viewporter_state: ViewporterState,
    pub cursor_shape_manager_state: CursorShapeManagerState,
    pub xdg_activation_state: XdgActivationState,
    pub session_lock_state: SessionLockManagerState,
    pub idle_notifier_state: IdleNotifierState<Self>,
    pub idle_inhibit_state: IdleInhibitManagerState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub pointer_gestures_state: PointerGesturesState,
    pub relative_pointer_state: RelativePointerManagerState,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub text_input_state: TextInputManagerState,
    pub input_method_state: InputMethodManagerState,
    pub virtual_keyboard_state: VirtualKeyboardManagerState,
    pub virtual_pointer_state: VirtualPointerManagerState,
    pub foreign_toplevel_list_state: ForeignToplevelListState,
    pub wlr_foreign_toplevel_state: WlrForeignToplevelManagerState,
    pub screencopy_state: ScreencopyManagerState,
    pub security_context_state: SecurityContextState,
    pub presentation_state: PresentationState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub fixes_state: FixesState,

    pub seat: Seat<Self>,
    pub pointer: PointerHandle<Self>,
    pub cursor_status: CursorImageStatus,
    pub cursor_position_hint: Option<(WlSurface, Point<f64, Logical>)>,
    pub dnd_icon: Option<DndIcon>,

    pub physical_keymap: Option<KeymapFile>,
    pub active_keymap_owner: KeymapOwner,
    pub keybind_tracker: KeybindTracker,

    pub idle_inhibit_surfaces: HashMap<ObjectId, (WlSurface, usize)>,
    pub pending_session_locker: Option<SessionLocker>,
    pub last_focused_window: Option<WindowId>,
    pub active_popup_grab: Option<PopupGrabState<B>>,
    pub on_demand_layer_focus: Option<LayerSurface>,
    pub pointer_focus_dirty: bool,
    pub last_pointer_hover: Option<(ObjectId, Point<f64, Logical>)>,
}

impl<B: BackendOps + 'static> KansoState<B> {
    /// Initialize compositor state, Wayland globals, IPC server, and optional config watcher.
    pub fn init(
        display: Display<Self>,
        loop_handle: LoopHandle<'static, Self>,
        backend: B,
        config: ValidatedConfig,
        config_path: Option<PathBuf>,
        start_session_guard: bool,
        start_xwayland: bool,
    ) -> Result<Self, String> {
        let dh = display.handle();
        let clock = Clock::new();

        let socket_source = ListeningSocketSource::new_auto()
            .map_err(|err| format!("failed binding Wayland socket: {err}"))?;
        let socket_name = socket_source.socket_name().to_string_lossy().into_owned();
        loop_handle
            .insert_source(socket_source, |client_stream, _, state| {
                if let Err(err) = state
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                {
                    warn!(error = %err, "failed inserting Wayland client");
                }
            })
            .map_err(|err| format!("failed inserting Wayland listening socket source: {err}"))?;

        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // Safety: `display` remains owned by this calloop source for its full lifetime.
                    let res = unsafe { display.get_mut().dispatch_clients(state) };
                    if let Err(err) = res {
                        warn!(error = %err, "error dispatching Wayland clients");
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| format!("failed inserting Wayland display source: {err}"))?;

        info!(socket = %socket_name, "listening on Wayland display");

        let ipc = IpcServerState::bind_and_register(&loop_handle, &socket_name)?;

        let compositor_state = CompositorState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let mut seat_state = SeatState::new();
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let wlr_data_control_state = WlrDataControlState::new::<Self, _>(
            &dh,
            Some(&primary_selection_state),
            client_is_unrestricted,
        );
        let ext_data_control_state = ExtDataControlState::new::<Self, _>(
            &dh,
            Some(&primary_selection_state),
            client_is_unrestricted,
        );
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let layer_shell_state =
            WlrLayerShellState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let fractional_scale_manager_state = FractionalScaleManagerState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let cursor_shape_manager_state = CursorShapeManagerState::new::<Self>(&dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let session_lock_state =
            SessionLockManagerState::new::<Self, _>(&dh, client_is_unrestricted);
        let idle_notifier_state = IdleNotifierState::new(&dh, loop_handle.clone());
        let idle_inhibit_state = IdleInhibitManagerState::new::<Self>(&dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&dh);
        let pointer_gestures_state = PointerGesturesState::new::<Self>(&dh);
        let relative_pointer_state = RelativePointerManagerState::new::<Self>(&dh);
        let keyboard_shortcuts_inhibit_state = KeyboardShortcutsInhibitState::new::<Self>(&dh);
        let text_input_state = TextInputManagerState::new::<Self>(&dh);
        let input_method_state =
            InputMethodManagerState::new::<Self, _>(&dh, client_is_unrestricted);
        let virtual_keyboard_state =
            VirtualKeyboardManagerState::new::<Self, _>(&dh, client_is_unrestricted);
        let virtual_pointer_state =
            VirtualPointerManagerState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let foreign_toplevel_list_state =
            ForeignToplevelListState::new_with_filter::<Self>(&dh, client_is_unrestricted);
        let wlr_foreign_toplevel_state =
            WlrForeignToplevelManagerState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let screencopy_state =
            ScreencopyManagerState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let security_context_state =
            SecurityContextState::new::<Self, _>(&dh, client_is_unrestricted);
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);
        let fixes_state = FixesState::new::<Self>(&dh);

        let seat_name = backend.seat_name();
        let mut seat = seat_state.new_wl_seat(&dh, seat_name);
        let pointer = seat.add_pointer();
        let _touch = seat.add_touch();

        let kb_cfg = &config.config.input.keyboard;
        let xkb = XkbConfig {
            layout: kb_cfg.xkb_layout.as_str(),
            variant: kb_cfg.xkb_variant.as_str(),
            ..Default::default()
        };
        let keyboard = seat
            .add_keyboard(xkb, kb_cfg.repeat_delay, kb_cfg.repeat_rate)
            .or_else(|err| {
                warn!(error = %err, "configured XKB layout failed; falling back to default XKB");
                seat.add_keyboard(
                    XkbConfig::default(),
                    kb_cfg.repeat_delay,
                    kb_cfg.repeat_rate,
                )
            })
            .map_err(|err| format!("failed creating seat keyboard: {err}"))?;
        let physical_keymap = Some(keyboard.keymap_file());

        let mut wm =
            StackingManager::new(config.config.general.workspaces, config.config.general.gap);
        wm.set_default_decoration(convert_decoration_mode(config.config.general.decoration));
        wm.set_mru_scope(convert_mru_scope(config.config.general.mru_scope));
        if let Err(err) = wm.set_rules(convert_window_rules(&config.config.window_rule)) {
            warn!(?err, "failed applying initial window rules");
        }

        let output_mode = config
            .config
            .outputs
            .state_file
            .as_deref()
            .and_then(load_output_mode_state_file)
            .unwrap_or_else(|| convert_output_mode(config.config.outputs.mode));
        let lid_closed = if start_session_guard {
            probe_initial_lid_closed()
        } else {
            false
        };

        let watcher = if config_path.is_some() {
            let (tx, rx) = smithay::reexports::calloop::channel::channel::<()>();
            let watched = config.watched_files();
            match ConfigWatcher::new(&watched, tx) {
                Ok(w) => {
                    if let Err(err) = loop_handle.insert_source(rx, |evt, _, state| {
                        if matches!(evt, ChannelEvent::Msg(())) {
                            state.schedule_debounced_reload();
                        }
                    }) {
                        warn!(error = %err, "failed registering config watcher channel");
                    }
                    Some(w)
                }
                Err(err) => {
                    warn!(error = %err, "failed initializing config file watcher");
                    None
                }
            }
        } else {
            None
        };

        let xwayland = if start_xwayland {
            XwaylandSupervisor::start(&config.config.xwayland, &loop_handle)
        } else {
            None
        };
        let extra_env = effective_extra_env(&config);
        let session_guard = if start_session_guard {
            let sock_str = ipc.socket_path().to_string_lossy().to_string();
            Some(SessionGuard::start(
                &socket_name,
                &sock_str,
                xwayland.as_ref().and_then(XwaylandSupervisor::display_name),
                &extra_env,
            ))
        } else {
            None
        };

        let mut power = PowerManager::new();
        power.arm_timers(&loop_handle, &config.config.idle);

        let logind = if start_session_guard {
            let inhibit = power.caffeine() && config.config.idle.caffeine_inhibit_logind;
            let delay_lock = should_hold_sleep_delay_lock(
                power.is_locked(),
                config.config.idle.lock_cmd.as_deref(),
            );
            Some(LogindBridge::start(&loop_handle, delay_lock, inhibit))
        } else {
            None
        };

        Ok(Self {
            backend,
            display_handle: dh,
            handle: loop_handle,
            clock,
            running: true,
            socket_name,
            wm,
            config,
            config_path,
            output_mode,
            lid_closed,
            power,
            ipc,
            watcher,
            reload_debounce_token: None,
            hotplug_debounce_token: None,
            logind,
            launcher: AppLauncher::new(),
            xwayland,
            session_guard,
            space: Space::default(),
            popups: PopupManager::default(),
            outputs: Vec::new(),
            windows: HashMap::new(),
            surface_to_window: HashMap::new(),
            pending_toplevels: HashMap::new(),
            compositor_state,
            shm_state,
            seat_state,
            output_manager_state,
            data_device_state,
            primary_selection_state,
            wlr_data_control_state,
            ext_data_control_state,
            xdg_shell_state,
            xdg_decoration_state,
            layer_shell_state,
            fractional_scale_manager_state,
            viewporter_state,
            cursor_shape_manager_state,
            xdg_activation_state,
            session_lock_state,
            idle_notifier_state,
            idle_inhibit_state,
            pointer_constraints_state,
            pointer_gestures_state,
            relative_pointer_state,
            keyboard_shortcuts_inhibit_state,
            text_input_state,
            input_method_state,
            virtual_keyboard_state,
            virtual_pointer_state,
            foreign_toplevel_list_state,
            wlr_foreign_toplevel_state,
            screencopy_state,
            security_context_state,
            presentation_state,
            single_pixel_buffer_state,
            fixes_state,
            seat,
            pointer,
            cursor_status: CursorImageStatus::default_named(),
            cursor_position_hint: None,
            dnd_icon: None,
            physical_keymap,
            active_keymap_owner: KeymapOwner::Physical,
            keybind_tracker: KeybindTracker::default(),
            idle_inhibit_surfaces: HashMap::new(),
            pending_session_locker: None,
            last_focused_window: None,
            active_popup_grab: None,
            on_demand_layer_focus: None,
            pointer_focus_dirty: false,
            last_pointer_hover: None,
        })
    }

    pub fn spawn_env(&self) -> SpawnEnv {
        SpawnEnv {
            wayland_display: Some(self.socket_name.clone()),
            kanso_socket: Some(self.ipc.socket_path().to_string_lossy().to_string()),
            x11_display: self
                .xwayland
                .as_ref()
                .and_then(XwaylandSupervisor::display_name)
                .map(str::to_owned),
            extra: effective_extra_env(&self.config),
        }
    }

    /// Returns `true` when an `ext_session_lock_v1` lock surface or locker confirmation is active.
    pub fn session_lock_active(&self) -> bool {
        self.power.is_locked()
            || self.pending_session_locker.is_some()
            || self.outputs.iter().any(|o| o.lock_surface.is_some())
    }

    /// Returns `true` when the session is locked or a session-lock transition is active.
    pub fn is_session_locked(&self) -> bool {
        self.session_lock_active() || self.power.is_locked()
    }

    /// Returns `true` if any connected output is external (`!is_internal`).
    pub fn has_external_output(&self) -> bool {
        self.outputs.iter().any(|mo| !mo.is_internal)
    }

    /// Returns `true` when Kanso should hold a `systemd-inhibit --mode=delay` lock for sleep locking.
    pub(crate) fn wants_sleep_delay_lock(&self) -> bool {
        should_hold_sleep_delay_lock(
            self.power.is_locked(),
            self.config.config.idle.lock_cmd.as_deref(),
        )
    }

    fn is_lock_surface(&self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        self.outputs.iter().any(|o| {
            o.lock_surface
                .as_ref()
                .is_some_and(|ls| ls.wl_surface() == &root)
        })
    }

    /// Trigger session locking using the configured `[idle].lock_cmd` and optional fade command.
    pub fn lock_session(&mut self, skip_fade: bool) {
        self.execute_power_actions(&[PowerAction::StartLock { skip_fade }]);
    }

    /// Resolve launcher candidates and focus/spawn/notify per `LaunchOutcome`.
    pub fn launch_app_candidates(&mut self, candidates: &[String], launch_mode: LaunchMode) {
        if self.is_session_locked() {
            return;
        }
        let env = self.spawn_env();
        let launcher_cfg = self.config.config.launcher.clone();
        let prev_ws = self.wm.active_workspace().get();
        let outcome = self.launcher.resolve_and_launch(
            candidates,
            launch_mode,
            launcher_cfg.as_ref(),
            &mut self.wm,
            &env,
        );
        match outcome {
            LaunchOutcome::FocusWindow(id) => {
                self.on_demand_layer_focus = None;
                let _ = self.wm.focus_window(id);
                self.sync_wm_to_wayland();
                self.broadcast_workspace_change_if_needed(prev_ws);
            }
            LaunchOutcome::ConfirmPending {
                app_name,
                timeout_ms,
            } => {
                self.ipc.broadcast_event(&Event::LaunchConfirmPending {
                    app: app_name,
                    timeout_ms,
                });
            }
            LaunchOutcome::Spawned { .. } | LaunchOutcome::NoOp => {}
        }
    }

    /// Process `systemd-logind` sleep/wake events on the main `calloop` thread.
    pub fn handle_logind_event(&mut self, event: LogindEvent) {
        match event {
            LogindEvent::PrepareForSleep(true) => {
                info!("logind PrepareForSleep(true) received");
                if let Some(ref mut logind) = self.logind {
                    logind.reset_monitor_backoff();
                    logind.bump_wake_hook_gen();
                }
                self.handle_power_event(PowerEvent::BeforeSleep);
                let waiting_for_locker =
                    !self.power.is_locked() && self.power.is_lock_child_running();
                let loop_h = self.handle.clone();
                if let Some(ref mut logind) = self.logind {
                    if waiting_for_locker {
                        logind.arm_sleep_fallback_timer(&loop_h);
                    } else {
                        logind.release_delay_lock(&loop_h);
                    }
                }
            }
            LogindEvent::PrepareForSleep(false) => {
                info!("logind PrepareForSleep(false) received");
                let loop_h = self.handle.clone();
                let wants_delay_lock = self.wants_sleep_delay_lock();
                let (hook_gen, hook_tx) = if let Some(ref mut logind) = self.logind {
                    logind.reset_monitor_backoff();
                    logind.cancel_sleep_fallback_timer(&loop_h);
                    if wants_delay_lock {
                        logind.acquire_delay_lock();
                    }
                    (logind.bump_wake_hook_gen(), logind.event_sender())
                } else {
                    (0, None)
                };

                if self.lid_closed && !self.has_external_output() {
                    debug!(
                        "lid closed without external output; suppressing display wake without before_wake_hook"
                    );
                    self.handle_power_event(PowerEvent::Resume {
                        spurious_wake: true,
                    });
                    return;
                }

                let hook_cmd = self
                    .config
                    .config
                    .outputs
                    .before_wake_hook
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                if let (Some(hook), Some(tx)) = (hook_cmd, hook_tx) {
                    let env = self.spawn_env();
                    if let Err(err) = std::thread::Builder::new()
                        .name("kanso-wake-hook".to_string())
                        .spawn(move || {
                            let spurious_wake = run_before_wake_hook(&hook, &env);
                            let _ = tx.send(LogindEvent::WakeHookCompleted {
                                gen: hook_gen,
                                spurious_wake,
                            });
                        })
                    {
                        warn!(error = %err, "failed spawning before_wake_hook thread; allowing wake");
                        self.handle_power_event(PowerEvent::Resume {
                            spurious_wake: false,
                        });
                    }
                } else {
                    self.handle_power_event(PowerEvent::Resume {
                        spurious_wake: false,
                    });
                }
            }
            LogindEvent::WakeHookCompleted { gen, spurious_wake } => {
                if self
                    .logind
                    .as_ref()
                    .is_some_and(|l| l.wake_hook_gen() == gen)
                {
                    self.handle_power_event(PowerEvent::Resume { spurious_wake });
                } else {
                    debug!(gen, "ignoring stale before_wake_hook completion");
                }
            }
            LogindEvent::MonitorExited => {
                let loop_h = self.handle.clone();
                if let Some(ref mut logind) = self.logind {
                    logind.on_monitor_exited(&loop_h);
                }
            }
        }
    }

    /// Spawn configured `[[autostart]]` commands once at standalone session startup.
    pub fn run_autostart(&self) {
        if self.config.autostart.is_empty() {
            return;
        }
        let env = self.spawn_env();
        info!(
            count = self.config.autostart.len(),
            "spawning autostart commands"
        );
        for cmd in &self.config.autostart {
            match cmd {
                AutostartCommand::Exec(argv) => spawn_command(argv, &env),
                AutostartCommand::ExecShell(shell_cmd) => spawn_shell(shell_cmd, &env),
            }
        }
    }

    pub fn request_quit(&mut self) {
        self.running = false;
    }

    pub fn shutdown_services(&mut self) {
        let handle = self.handle.clone();
        self.power.cancel_timers(&handle);
        if let Some(tok) = self.reload_debounce_token.take() {
            self.handle.remove(tok);
        }
        if let Some(tok) = self.hotplug_debounce_token.take() {
            self.handle.remove(tok);
        }
        if let Some(ref mut logind) = self.logind {
            logind.shutdown(&handle);
        }
        self.logind = None;
        if let Some(ref mut xw) = self.xwayland {
            xw.shutdown_sources(&handle);
            xw.shutdown();
        }
        if let Some(ref mut guard) = self.session_guard {
            guard.shutdown();
        }
    }

    pub(crate) fn on_xwayland_socket_ready(&mut self, active_idx: usize) -> PostAction {
        if let Some(ref mut xw) = self.xwayland {
            xw.on_socket_ready(
                active_idx,
                &self.config.config.xwayland,
                &mut self.display_handle,
                &self.handle,
            )
        } else {
            PostAction::Disable
        }
    }

    fn schedule_debounced_reload(&mut self) {
        if let Some(tok) = self.reload_debounce_token.take() {
            self.handle.remove(tok);
        }
        if let Ok(tok) = self.handle.insert_source(
            Timer::from_duration(Duration::from_millis(100)),
            |_, _, state| {
                state.reload_debounce_token = None;
                if let Err(err) = state.reload_config() {
                    warn!(error = %err, "watched config reload failed; retaining active config");
                }
                TimeoutAction::Drop
            },
        ) {
            self.reload_debounce_token = Some(tok);
        }
    }

    /// Atomically reload configuration from disk. Keeps the existing running configuration intact
    /// if loading or validation fails.
    pub fn reload_config(&mut self) -> Result<(), String> {
        let Some(path) = self.config_path.clone() else {
            let msg = "no config file path configured for reload".to_string();
            self.ipc.broadcast_event(&Event::ConfigReloaded {
                ok: false,
                error: Some(msg.clone()),
            });
            return Err(msg);
        };

        let new_cfg = match load_and_validate(&path) {
            Ok(cfg) => cfg,
            Err(errs) => {
                let msg = kanso_config::format_errors(&errs);
                self.ipc.broadcast_event(&Event::ConfigReloaded {
                    ok: false,
                    error: Some(msg.clone()),
                });
                return Err(msg);
            }
        };

        let prev_ws = self.wm.active_workspace().get();
        let rules = convert_window_rules(&new_cfg.config.window_rule);
        if let Err(err) = self
            .wm
            .set_workspaces_and_rules(new_cfg.config.general.workspaces, rules)
        {
            let msg = err.to_string();
            self.ipc.broadcast_event(&Event::ConfigReloaded {
                ok: false,
                error: Some(msg.clone()),
            });
            return Err(msg);
        }

        self.wm.set_gap(new_cfg.config.general.gap);
        self.wm
            .set_default_decoration(convert_decoration_mode(new_cfg.config.general.decoration));
        self.wm
            .set_mru_scope(convert_mru_scope(new_cfg.config.general.mru_scope));

        let kb_cfg = &new_cfg.config.input.keyboard;
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.change_repeat_info(kb_cfg.repeat_rate, kb_cfg.repeat_delay);
            let xkb = XkbConfig {
                layout: kb_cfg.xkb_layout.as_str(),
                variant: kb_cfg.xkb_variant.as_str(),
                ..Default::default()
            };
            if keyboard.set_xkb_config(self, xkb).is_ok() {
                self.physical_keymap = Some(keyboard.keymap_file());
                self.active_keymap_owner = KeymapOwner::Physical;
            } else {
                warn!("reloaded XKB configuration failed to compile; keeping prior keymap");
            }
        }

        self.backend.reapply_libinput_config(&new_cfg.config.input);

        let watched = new_cfg.watched_files();
        self.output_mode = new_cfg
            .config
            .outputs
            .state_file
            .as_deref()
            .and_then(load_output_mode_state_file)
            .unwrap_or_else(|| convert_output_mode(new_cfg.config.outputs.mode));
        self.config = new_cfg;
        self.launcher.invalidate_catalog();
        self.keybind_tracker.reset();

        if let Some(ref mut watcher) = self.watcher {
            watcher.sync_watches(&watched);
        }

        let loop_handle = self.handle.clone();
        let wants_delay_lock = self.wants_sleep_delay_lock();
        if let Some(ref mut logind) = self.logind {
            logind.sync_delay_lock(&loop_handle, wants_delay_lock);
            let inhibit = self.power.caffeine() && self.config.config.idle.caffeine_inhibit_logind;
            logind.sync_caffeine_inhibitor(&loop_handle, inhibit);
        }

        self.recompute_output_layout();
        let idle_cfg = self.config.config.idle.clone();
        self.power.arm_timers(&loop_handle, &idle_cfg);
        self.sync_wm_to_wayland();
        self.broadcast_workspace_change_if_needed(prev_ws);

        info!(path = %path.display(), "reloaded Kanso configuration");
        self.ipc.broadcast_event(&Event::ConfigReloaded {
            ok: true,
            error: None,
        });
        Ok(())
    }

    pub fn set_output_mode(&mut self, mode: OutputMode) {
        self.output_mode = mode;
        if let Some(ref raw) = self.config.config.outputs.state_file {
            save_output_mode_state_file(raw, mode);
        }
        self.recompute_output_layout();
    }

    /// Migrate windows off `removed_output_name` onto an enabled fallback output.
    pub fn migrate_output_windows(&mut self, removed_output_name: &str) {
        let Some(mut fallback) = self.primary_enabled_output() else {
            return;
        };
        if fallback.name() == removed_output_name {
            let Some(other) = self
                .outputs
                .iter()
                .find(|o| o.enabled && o.output.name() != removed_output_name)
                .map(|o| o.output.clone())
            else {
                return;
            };
            fallback = other;
        }
        let fallback_workarea = self.workarea_for_output(&fallback);
        let migrated = self.wm.migrate_windows_from_output(
            &OutputId::new(removed_output_name),
            &OutputId::new(fallback.name()),
            fallback_workarea,
        );
        if !migrated.is_empty() {
            self.sync_wm_to_wayland();
        }
    }

    /// Trigger configured `[outputs].on_external_connected_cmd` after a 500ms debounce when
    /// unlocked and DPMS-on, passing `KANSO_HOTPLUG_OUTPUT=<output_name>`.
    pub fn on_external_output_connected(&mut self, output_name: &str) {
        if self
            .config
            .config
            .outputs
            .on_external_connected_cmd
            .is_none()
            || self.power.is_locked()
            || !self.power.is_dpms_on()
        {
            return;
        }
        if let Some(tok) = self.hotplug_debounce_token.take() {
            self.handle.remove(tok);
        }
        let out_name = output_name.to_string();
        if let Ok(tok) = self.handle.insert_source(
            Timer::from_duration(Duration::from_millis(500)),
            move |_, _, state| {
                state.hotplug_debounce_token = None;
                if state.power.is_locked() || !state.power.is_dpms_on() {
                    return TimeoutAction::Drop;
                }
                let Some(ref raw_cmd) = state.config.config.outputs.on_external_connected_cmd
                else {
                    return TimeoutAction::Drop;
                };
                let cmd_str = kanso_config::expand_tilde(raw_cmd.trim())
                    .to_string_lossy()
                    .to_string();
                let mut env = state.spawn_env();
                env.extra
                    .insert("KANSO_HOTPLUG_OUTPUT".to_string(), out_name.clone());
                spawn_shell(&cmd_str, &env);
                TimeoutAction::Drop
            },
        ) {
            self.hotplug_debounce_token = Some(tok);
        }
    }

    /// Recompute multi-output layout and scales via [`OutputPolicyEngine`] before advertising
    /// or updating `wl_output`.
    pub fn recompute_output_layout(&mut self) {
        if self.outputs.is_empty() {
            return;
        }
        let previously_enabled: Vec<String> = self
            .outputs
            .iter()
            .filter(|o| o.enabled)
            .map(|o| o.output.name())
            .collect();
        let snapshots: Vec<ConnectorSnapshot> =
            self.outputs.iter().map(|o| o.snapshot.clone()).collect();
        let rules = convert_scale_rules(&self.config.config.outputs.scale_rules);
        let lid_flag = if self.config.config.outputs.lid_closed_external_only {
            self.lid_closed
        } else {
            false
        };
        let decisions =
            OutputPolicyEngine::compute_layout(self.output_mode, lid_flag, &snapshots, &rules);
        self.backend
            .apply_output_layout(&mut self.outputs, &decisions, &mut self.space);

        // Arrange layer surfaces on enabled outputs before migrating windows so fallback
        // workareas reflect current exclusive zones.
        for mo in &self.outputs {
            if mo.enabled {
                let mut map = layer_map_for_output(&mo.output);
                map.arrange();
            }
        }
        let disabled_outputs: Vec<String> = self
            .outputs
            .iter()
            .filter(|mo| {
                !mo.enabled
                    && previously_enabled
                        .iter()
                        .any(|name| name == &mo.output.name())
            })
            .map(|mo| mo.output.name())
            .collect();
        for name in disabled_outputs {
            self.migrate_output_windows(&name);
        }
        self.fail_inactive_screencopy_frames();
        self.broadcast_outputs_changed();
        self.sync_wm_to_wayland();
    }

    pub fn fail_inactive_screencopy_frames(&mut self) {
        let locked = self.is_session_locked();
        let inactive: Vec<Output> = self
            .outputs
            .iter()
            .filter(|mo| locked || !mo.enabled || !mo.dpms_on)
            .map(|mo| mo.output.clone())
            .collect();
        for output in inactive {
            self.screencopy_state.fail_output_frames(&output);
        }
        if locked {
            for output in self.screencopy_state.pending_outputs() {
                self.screencopy_state.fail_output_frames(&output);
            }
        }
    }

    pub fn output_infos(&self) -> Vec<OutputInfo> {
        let focused_out = self
            .wm
            .focused_window()
            .and_then(|id| self.wm.window(id))
            .map(|w| w.output.clone());
        let first_enabled = self
            .outputs
            .iter()
            .find(|o| o.enabled)
            .map(|o| OutputId::new(o.output.name()));

        self.outputs
            .iter()
            .map(|mo| {
                let mode = mo.output.current_mode();
                let loc = mo.output.current_location();
                let scale = mo.output.current_scale().fractional_scale();
                let out_id = OutputId::new(mo.output.name());
                let focused = focused_out
                    .as_ref()
                    .map(|f| f == &out_id)
                    .unwrap_or_else(|| first_enabled.as_ref() == Some(&out_id));
                OutputInfo {
                    name: mo.output.name(),
                    width: mode.map(|m| m.size.w.max(0) as u32).unwrap_or(0),
                    height: mode.map(|m| m.size.h.max(0) as u32).unwrap_or(0),
                    refresh_mhz: mode.map(|m| m.refresh.max(0) as u32).unwrap_or(0),
                    scale,
                    x: loc.x,
                    y: loc.y,
                    enabled: mo.enabled,
                    dpms_on: mo.dpms_on,
                    is_internal: mo.is_internal,
                    focused,
                }
            })
            .collect()
    }

    pub fn window_info(&self, w: &WindowState) -> WindowInfo {
        let is_xwayland = self.windows.get(&w.id).is_some_and(|m| m.is_xwayland);
        WindowInfo {
            id: w.id.0,
            app_id: w.app_id.clone(),
            title: w.title.clone(),
            workspace: w.workspace.get(),
            output: Some(w.output.as_str().to_owned()),
            x: w.rect.x.round() as i32,
            y: w.rect.y.round() as i32,
            width: w.rect.width.round().max(0.0) as u32,
            height: w.rect.height.round().max(0.0) as u32,
            focused: self.wm.focused_window() == Some(w.id),
            maximized: w.maximized,
            fullscreen: w.fullscreen,
            minimized: w.minimized,
            always_on_top: w.always_on_top,
            is_xwayland,
        }
    }

    pub fn workspace_infos(&self) -> Vec<WorkspaceInfo> {
        let count = self.wm.workspace_count();
        let active = self.wm.active_workspace();
        let default_output = self.primary_enabled_output().map(|o| o.name());

        (1..=count)
            .filter_map(WorkspaceId::new)
            .map(|ws| {
                let window_count = self.wm.windows().filter(|w| w.workspace == ws).count();
                WorkspaceInfo {
                    id: ws.get(),
                    name: ws.get().to_string(),
                    focused: ws == active,
                    window_count,
                    output: default_output.clone(),
                }
            })
            .collect()
    }

    pub fn broadcast_outputs_changed(&mut self) {
        let outputs = self.output_infos();
        self.ipc.broadcast_event(&Event::OutputChanged { outputs });
    }

    /// Synchronize [`StackingManager`] state to Wayland surfaces, `Space`, foreign toplevels,
    /// keyboard focus, and IPC focus change events.
    pub fn sync_wm_to_wayland(&mut self) {
        let active_ws = self.wm.active_workspace();
        let focused_id = self.wm.focused_window();

        // Update mapped windows' Space placement, Z-order, and toplevel configure states.
        let all_ids: Vec<WindowId> = self.windows.keys().copied().collect();
        for id in &all_ids {
            let Some(wm_state) = self.wm.window(*id).cloned() else {
                continue;
            };
            let out = self.output_by_name(wm_state.output.as_str());
            let scale = out
                .as_ref()
                .map(|o| o.current_scale().fractional_scale())
                .unwrap_or(1.0);
            let (loc_x, loc_y, target_w, target_h) =
                pixel_grid_configure_rect(wm_state.rect, scale);

            let Some(managed) = self.windows.get(id) else {
                continue;
            };

            let visible = !wm_state.minimized && wm_state.workspace == active_ws;
            let activated = !self.is_session_locked() && focused_id == Some(*id);

            managed.window.set_activated(activated);
            managed.toplevel.with_pending_state(|s| {
                set_or_unset_state(&mut s.states, xdg_toplevel::State::Activated, activated);
                set_or_unset_state(
                    &mut s.states,
                    xdg_toplevel::State::Maximized,
                    wm_state.maximized,
                );
                set_or_unset_state(
                    &mut s.states,
                    xdg_toplevel::State::Fullscreen,
                    wm_state.fullscreen,
                );

                let (tiled_left, tiled_right, tiled_top, tiled_bottom) = match wm_state.snapped {
                    Some(SnapTarget::Half(Edge::Left)) => (true, false, false, false),
                    Some(SnapTarget::Half(Edge::Right)) => (false, true, false, false),
                    Some(SnapTarget::Half(Edge::Up)) => (false, false, true, false),
                    Some(SnapTarget::Half(Edge::Down)) => (false, false, false, true),
                    Some(SnapTarget::QuarterTopLeft) => (true, false, true, false),
                    Some(SnapTarget::QuarterTopRight) => (false, true, true, false),
                    Some(SnapTarget::QuarterBottomLeft) => (true, false, false, true),
                    Some(SnapTarget::QuarterBottomRight) => (false, true, false, true),
                    None => (false, false, false, false),
                };
                set_or_unset_state(&mut s.states, xdg_toplevel::State::TiledLeft, tiled_left);
                set_or_unset_state(&mut s.states, xdg_toplevel::State::TiledRight, tiled_right);
                set_or_unset_state(&mut s.states, xdg_toplevel::State::TiledTop, tiled_top);
                set_or_unset_state(
                    &mut s.states,
                    xdg_toplevel::State::TiledBottom,
                    tiled_bottom,
                );

                if wm_state.has_wm_size
                    || wm_state.maximized
                    || wm_state.fullscreen
                    || wm_state.snapped.is_some()
                {
                    s.size = Some((target_w, target_h).into());
                } else {
                    s.size = None;
                }
            });
            managed.toplevel.send_pending_configure();

            if visible {
                let loc: Point<i32, Logical> = (loc_x, loc_y).into();
                self.space
                    .map_element(managed.window.clone(), loc, activated);
            } else {
                self.space.unmap_elem(&managed.window);
            }

            self.wlr_foreign_toplevel_state
                .sync_toplevel(&wm_state, out.as_ref(), activated);
        }

        // Raise elements in Space according to `StackingManager::render_order()` bottom-to-top.
        let locked = self.is_session_locked();
        for id in self.wm.render_order() {
            if let Some(managed) = self.windows.get(&id) {
                self.space
                    .raise_element(&managed.window, !locked && focused_id == Some(id));
            }
        }

        self.refresh_popup_grab();
        let exclusive_layer = if self.is_session_locked() {
            None
        } else {
            self.exclusive_keyboard_layer()
        };
        let on_demand_layer = if self.is_session_locked() || exclusive_layer.is_some() {
            None
        } else {
            self.active_on_demand_layer()
        };

        // Synchronize keyboard focus (lock surface > exclusive layer > on-demand layer > focused window).
        let serial = SERIAL_COUNTER.next_serial();
        let desired_focus = if self.is_session_locked() {
            self.outputs
                .iter()
                .find_map(|o| o.lock_surface.as_ref())
                .map(|ls| FocusTarget(ls.wl_surface().clone()))
        } else if let Some(layer) = exclusive_layer {
            Some(FocusTarget(layer.wl_surface().clone()))
        } else if let Some(layer) = on_demand_layer {
            Some(FocusTarget(layer.wl_surface().clone()))
        } else {
            focused_id
                .and_then(|id| self.windows.get(&id))
                .map(|m| FocusTarget(m.toplevel.wl_surface().clone()))
        };

        let same_grab_root = self
            .active_popup_grab
            .as_ref()
            .is_some_and(|g| desired_focus.as_ref().is_some_and(|f| f.0 == g.root));
        if self.active_popup_grab.is_some() && !same_grab_root {
            self.dismiss_active_popup_grab();
        }

        let holding_popup_kb_grab = self
            .active_popup_grab
            .as_ref()
            .is_some_and(|g| g.has_keyboard_grab && same_grab_root);

        if let Some(keyboard) = self.seat.get_keyboard() {
            if !holding_popup_kb_grab && keyboard.current_focus() != desired_focus {
                let clearing = desired_focus.is_none();
                keyboard.set_focus(self, desired_focus, serial);
                if clearing {
                    let seat = self.seat.clone();
                    self.focus_changed(&seat, None);
                }
            }
        }

        if !self.is_session_locked() && self.last_focused_window != focused_id {
            self.last_focused_window = focused_id;
            let (app_id, title) = focused_id
                .and_then(|id| self.wm.window(id))
                .map(|w| (Some(w.app_id.clone()), Some(w.title.clone())))
                .unwrap_or((None, None));
            self.ipc.broadcast_event(&Event::WindowFocusChanged {
                id: focused_id.map(|w| w.0),
                app_id,
                title,
            });
        }

        self.reconcile_idle_inhibition();
        self.schedule_pointer_focus_update();
        self.backend.request_redraw();
    }

    /// Handle a single decoded IPC [`Request`].
    pub fn handle_ipc_request(&mut self, client_id: u64, req: Request) -> Response {
        if self.is_session_locked()
            && !matches!(
                req,
                Request::GetVersion | Request::GetStatus | Request::Quit
            )
        {
            return Response::Error {
                message: "session is locked".to_string(),
            };
        }

        match req {
            Request::GetVersion => Response::Version {
                protocol_version: PROTOCOL_VERSION,
                kanso_version: env!("KANSO_VERSION_STRING").to_string(),
            },
            Request::GetStatus => Response::Status {
                locked: self.power.is_locked(),
                dpms_on: self.power.is_dpms_on(),
                caffeine: self.power.caffeine(),
                output_mode: output_mode_name(self.output_mode).to_string(),
            },
            Request::GetOutputs => Response::Outputs {
                outputs: self.output_infos(),
            },
            Request::GetWindows => {
                let mut windows: Vec<WindowInfo> =
                    self.wm.windows().map(|w| self.window_info(w)).collect();
                windows.sort_by_key(|w| w.id);
                Response::Windows { windows }
            }
            Request::GetWorkspaces => Response::Workspaces {
                workspaces: self.workspace_infos(),
            },
            Request::GetFocusedWindow => {
                let window = self
                    .wm
                    .focused_window()
                    .and_then(|id| self.wm.window(id))
                    .map(|w| self.window_info(w));
                Response::FocusedWindow { window }
            }
            Request::FocusWindow { id } => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                match self.wm.focus_window(WindowId(id)) {
                    Ok(()) => {
                        self.sync_wm_to_wayland();
                        self.broadcast_workspace_change_if_needed(prev_ws);
                        Response::Ok
                    }
                    Err(err) => Response::Error {
                        message: err.to_string(),
                    },
                }
            }
            Request::CloseWindow { id } => {
                self.on_demand_layer_focus = None;
                let target = id.map(WindowId).or_else(|| self.wm.focused_window());
                if let Some(win_id) = target {
                    if self.windows.contains_key(&win_id) {
                        self.close_window(win_id);
                        Response::Ok
                    } else {
                        Response::Error {
                            message: format!("window {win_id:?} not found"),
                        }
                    }
                } else {
                    Response::Ok
                }
            }
            Request::SnapWindow { edge } => {
                let Some(parsed_edge) = parse_edge_str(&edge) else {
                    return Response::Error {
                        message: format!("invalid snap edge `{edge}`"),
                    };
                };
                if let Some(id) = self.wm.focused_window() {
                    self.snap_window(id, kanso_core::SnapTarget::Half(parsed_edge));
                }
                Response::Ok
            }
            Request::ToggleMaximize => {
                if let Some(id) = self.wm.focused_window() {
                    self.toggle_maximize_window(id);
                }
                Response::Ok
            }
            Request::ToggleFullscreen => {
                if let Some(id) = self.wm.focused_window() {
                    self.toggle_fullscreen_window(id, None);
                }
                Response::Ok
            }
            Request::UnminimizeLast => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.unminimize_last().is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
                Response::Ok
            }
            Request::MruPingPong => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.mru_ping_pong().is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
                Response::Ok
            }
            Request::NextWindow => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.mru_cycle(1).is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
                Response::Ok
            }
            Request::PreviousWindow => {
                self.on_demand_layer_focus = None;
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.mru_cycle(-1).is_some() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
                Response::Ok
            }
            Request::GoToWorkspace { workspace } => match self.go_to_workspace(workspace) {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            },
            Request::SendToWorkspace { workspace, follow } => {
                if let Some(id) = self.wm.focused_window() {
                    match self.send_window_to_workspace(id, workspace, follow) {
                        Ok(()) => Response::Ok,
                        Err(message) => Response::Error { message },
                    }
                } else {
                    Response::Error {
                        message: "no focused window".to_string(),
                    }
                }
            }
            Request::SetOutputMode { mode } => {
                let Some(parsed) = parse_output_mode_str(&mode) else {
                    return Response::Error {
                        message: format!("invalid output mode `{mode}`"),
                    };
                };
                info!(mode = output_mode_name(parsed), "IPC output mode change");
                self.set_output_mode(parsed);
                Response::Ok
            }
            Request::SetDpms { enabled } => {
                self.handle_power_event(PowerEvent::ForceDpms(enabled));
                Response::Ok
            }
            Request::SetCaffeine { enabled } => {
                match enabled {
                    None => self.handle_power_event(PowerEvent::ToggleCaffeine),
                    Some(target) => {
                        if self.power.caffeine() != target {
                            self.handle_power_event(PowerEvent::ToggleCaffeine);
                        }
                    }
                }
                Response::Ok
            }
            Request::Lock { skip_fade } => {
                self.lock_session(skip_fade);
                Response::Ok
            }
            Request::LaunchApp {
                candidates,
                launch_mode,
            } => {
                let resolved_mode = match launch_mode {
                    Some(raw) => match parse_launch_mode_str(&raw) {
                        Some(mode) => mode,
                        None => {
                            return Response::Error {
                                message: format!("invalid launch mode `{raw}`"),
                            };
                        }
                    },
                    None => self
                        .config
                        .config
                        .launcher
                        .as_ref()
                        .map(|l| l.default_launch)
                        .unwrap_or_default(),
                };
                self.launch_app_candidates(&candidates, resolved_mode);
                Response::Ok
            }
            Request::ReloadConfig => match self.reload_config() {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            },
            Request::Quit => {
                self.request_quit();
                Response::Ok
            }
            Request::Subscribe => {
                self.ipc.mark_subscribed(client_id);
                Response::Ok
            }
        }
    }

    fn effective_decoration_mode(
        &self,
        app_id: Option<&str>,
        title: Option<&str>,
    ) -> zxdg_toplevel_decoration_v1::Mode {
        let mut mode = convert_decoration_mode(self.config.config.general.decoration);
        for rule in self.config.matching_window_rules(app_id, title) {
            if let Some(dec) = rule.decoration {
                mode = convert_decoration_mode(dec);
            }
        }
        match mode {
            DecorationMode::Client => zxdg_toplevel_decoration_v1::Mode::ClientSide,
            DecorationMode::Server => zxdg_toplevel_decoration_v1::Mode::ServerSide,
        }
    }

    fn map_new_toplevel(&mut self, pending: PendingToplevel) {
        let PendingToplevel {
            toplevel,
            initial_maximize,
            initial_fullscreen,
            initial_minimize,
            ..
        } = pending;
        let surface_id = toplevel.wl_surface().id();
        if self.surface_to_window.contains_key(&surface_id) {
            return;
        }

        let client = self.display_handle.get_client(surface_id.clone()).ok();
        let client_xwayland = client
            .as_ref()
            .and_then(|c| c.get_data::<ClientState>())
            .is_some_and(|d| d.is_xwayland);
        let pid_xwayland = self
            .xwayland
            .as_ref()
            .and_then(XwaylandSupervisor::pid)
            .is_some_and(|xw_pid| {
                client
                    .as_ref()
                    .and_then(|c| c.get_credentials(&self.display_handle).ok())
                    .is_some_and(|creds| u32::try_from(creds.pid).ok() == Some(xw_pid))
            });
        let is_xwayland = client_xwayland || pid_xwayland;
        let locked = self.is_session_locked();
        let prev_focused = locked.then(|| self.wm.focused_window()).flatten();

        let (app_id, title) = read_toplevel_metadata(toplevel.wl_surface());
        let output = self.primary_enabled_output();
        let out_id = output
            .as_ref()
            .map(|o| OutputId::new(o.name()))
            .unwrap_or_else(|| OutputId::new("HEADLESS-1"));
        let workarea = output
            .as_ref()
            .map(|o| self.workarea_for_output(o))
            .unwrap_or_else(|| LogicalRect::new(0.0, 0.0, 1280.0, 720.0));

        let window = Window::new_wayland_window(toplevel.clone());
        window.on_commit();
        let geo_size = window.geometry().size;
        let logical_size = if geo_size.w > 0 && geo_size.h > 0 {
            (f64::from(geo_size.w), f64::from(geo_size.h))
        } else {
            let scale = output
                .as_ref()
                .map(|o| o.current_scale().fractional_scale().max(0.1))
                .unwrap_or(1.0);
            surface_buffer_size(toplevel.wl_surface())
                .map(|(w, h)| (w / scale, h / scale))
                .unwrap_or((800.0, 600.0))
        };
        let init_w = logical_size.0.clamp(1.0, workarea.width.max(1.0));
        let init_h = logical_size.1.clamp(1.0, workarea.height.max(1.0));
        let offset = ((self.windows.len() % 8) as f64) * 24.0;
        let init_x = workarea.x + ((workarea.width - init_w) * 0.5).max(0.0) + offset;
        let init_y = workarea.y + ((workarea.height - init_h) * 0.5).max(0.0) + offset;
        let initial_rect = LogicalRect::new(init_x, init_y, init_w, init_h);

        let id = self.wm.add_window(
            app_id.clone(),
            title.clone(),
            initial_rect,
            out_id,
            workarea,
        );

        let ext_handle = self
            .foreign_toplevel_list_state
            .new_toplevel::<Self>(&title, &app_id);

        self.surface_to_window.insert(surface_id, id);
        self.windows.insert(
            id,
            ManagedWindow {
                id,
                window,
                toplevel,
                ext_foreign_handle: Some(ext_handle),
                is_xwayland,
            },
        );

        if let Some(preferred_out) = initial_maximize {
            if let Some(out) = preferred_out.or_else(|| self.output_for_window(id)) {
                let wa = self.workarea_for_output(&out);
                let _ = self.wm.toggle_maximize(id, wa, OutputId::new(out.name()));
            }
        }
        if let Some(preferred_out) = initial_fullscreen {
            if let Some(out) = preferred_out.or_else(|| self.output_for_window(id)) {
                let out_rect = self.output_logical_rect(&out);
                let _ = self.wm.set_window_output(id, OutputId::new(out.name()));
                let _ = self.wm.toggle_fullscreen(id, out_rect);
            }
        }
        if initial_minimize {
            let _ = self.wm.set_minimized(id, true);
        }
        if locked && self.wm.focused_window() == Some(id) {
            if let Some(prev_id) = prev_focused {
                let _ = self.wm.focus_window(prev_id);
            }
        } else if !locked && self.wm.focused_window() == Some(id) {
            self.on_demand_layer_focus = None;
        }

        if let Some(wm_state) = self.wm.window(id).cloned() {
            let target_out = self.output_by_name(wm_state.output.as_str()).or(output);
            self.wlr_foreign_toplevel_state.add_toplevel::<Self>(
                &wm_state,
                target_out.as_ref(),
                !locked && self.wm.focused_window() == Some(id),
            );
            if !locked {
                let info = self.window_info(&wm_state);
                self.ipc
                    .broadcast_event(&Event::WindowOpened { window: info });
            }
        }

        self.sync_wm_to_wayland();
    }

    fn unmap_toplevel_surface(&mut self, surface_id: &ObjectId, keep_pending: bool) {
        let Some(win_id) = self.surface_to_window.remove(surface_id) else {
            return;
        };
        let Some(managed) = self.windows.remove(&win_id) else {
            return;
        };

        self.space.unmap_elem(&managed.window);
        if let Some(ext_handle) = managed.ext_foreign_handle {
            self.foreign_toplevel_list_state
                .remove_toplevel(&ext_handle);
        }
        self.wlr_foreign_toplevel_state.remove_toplevel(win_id);
        let _ = self.wm.remove_window(win_id);

        if !self.is_session_locked() {
            self.ipc
                .broadcast_event(&Event::WindowClosed { id: win_id.0 });
        }

        if keep_pending {
            self.pending_toplevels.insert(
                surface_id.clone(),
                PendingToplevel {
                    toplevel: managed.toplevel,
                    requested_decoration: None,
                    initial_maximize: None,
                    initial_fullscreen: None,
                    initial_minimize: false,
                },
            );
        }

        self.sync_wm_to_wayland();
    }

    pub(crate) fn has_active_surface_idle_inhibitor(&self) -> bool {
        let active_ws = self.wm.active_workspace();
        for (surf, _) in self.idle_inhibit_surfaces.values() {
            if !surf.alive() {
                continue;
            }
            if let Some(win_id) = self.surface_to_window.get(&surf.id()) {
                if let Some(w) = self.wm.window(*win_id) {
                    if !w.minimized && w.workspace == active_ws {
                        return true;
                    }
                }
            } else {
                // Layer/lock surface with active inhibitor.
                return true;
            }
        }
        false
    }

    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let (mut target, root_loc) = if let Some(win_id) = self.surface_to_window.get(&root.id()) {
            let Some(managed) = self.windows.get(win_id) else {
                return;
            };
            let Some(win_loc) = self.space.element_location(&managed.window) else {
                return;
            };
            let Some(out_geo) = self
                .output_for_window(*win_id)
                .and_then(|o| self.space.output_geometry(&o))
            else {
                return;
            };
            (out_geo, win_loc)
        } else {
            let Some(layer_bounds) = self.outputs.iter().filter(|mo| mo.enabled).find_map(|mo| {
                let out_geo = self.space.output_geometry(&mo.output)?;
                let map = layer_map_for_output(&mo.output);
                let layer = map.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)?;
                let layer_geo = map.layer_geometry(layer)?;
                Some((out_geo, out_geo.loc + layer_geo.loc))
            }) else {
                return;
            };
            layer_bounds
        };

        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= root_loc;

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    fn resolve_root_surface(&self, surface: &WlSurface) -> WlSurface {
        let mut current = surface.clone();
        for _ in 0..16 {
            while let Some(parent) = get_parent(&current) {
                current = parent;
            }
            if let Some(popup) = self.popups.find_popup(&current) {
                match popup {
                    PopupKind::Xdg(xdg_popup) => {
                        if let Some(parent) = xdg_popup.get_parent_surface() {
                            current = parent;
                            continue;
                        }
                    }
                    PopupKind::InputMethod(im_popup) => {
                        if let Some(parent) = im_popup.get_parent() {
                            current = parent.surface.clone();
                            continue;
                        }
                    }
                }
            }
            break;
        }
        current
    }

    fn request_redraw_for_surface(&mut self, surface: &WlSurface) {
        let root = self.resolve_root_surface(surface);

        if self.power.is_locked() {
            for mo in &self.outputs {
                if mo.enabled
                    && mo
                        .lock_surface
                        .as_ref()
                        .is_some_and(|lock| lock.wl_surface() == &root)
                {
                    self.backend.request_redraw_output(&mo.output);
                    return;
                }
            }
            return;
        }

        if let Some(win_id) = self.surface_to_window.get(&root.id()).copied() {
            if let Some(managed) = self.windows.get(&win_id) {
                let mut targeted = false;
                for out in self.space.outputs_for_element(&managed.window) {
                    self.backend.request_redraw_output(&out);
                    targeted = true;
                }
                if !targeted && self.wm.window(win_id).is_some_and(|w| !w.minimized) {
                    if let Some(out) = self.output_for_window(win_id) {
                        self.backend.request_redraw_output(&out);
                    }
                }
            }
            return;
        }

        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let found = {
                let map = layer_map_for_output(&mo.output);
                map.layer_for_surface(&root, WindowSurfaceType::ALL)
                    .is_some()
            };
            if found {
                self.backend.request_redraw_output(&mo.output);
                return;
            }
        }

        let is_pointer_attached = matches!(
            &self.cursor_status,
            CursorImageStatus::Surface(s) if s == &root
        ) || self
            .dnd_icon
            .as_ref()
            .is_some_and(|dnd| dnd.surface == root);
        if is_pointer_attached {
            let pos = self.pointer.current_location();
            if let Some(out) = self.output_at(pos) {
                self.backend.request_redraw_output(&out);
            } else {
                self.backend.request_redraw();
            }
        }
    }
}

fn read_toplevel_metadata(surface: &WlSurface) -> (String, String) {
    with_states(surface, |states| {
        let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else {
            return (String::new(), String::new());
        };
        let guard = lock_or_recover(data);
        (
            guard.app_id.clone().unwrap_or_default(),
            guard.title.clone().unwrap_or_default(),
        )
    })
}

fn surface_has_buffer(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .map(|data| lock_or_recover(data).buffer().is_some())
            .unwrap_or(false)
    })
}

fn surface_buffer_size(surface: &WlSurface) -> Option<(f64, f64)> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|data| lock_or_recover(data).buffer_size())
            .map(|s| (s.w as f64, s.h as f64))
    })
}

impl<B: BackendOps + 'static> BufferHandler for KansoState<B> {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl<B: BackendOps + 'static> CompositorHandler for KansoState<B> {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        static FALLBACK_CLIENT_STATE: OnceLock<CompositorClientState> = OnceLock::new();
        if let Some(state) = client.get_data::<ClientState>() {
            return &state.compositor_state;
        }
        FALLBACK_CLIENT_STATE.get_or_init(CompositorClientState::default)
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            let mut acquire_point = None;
            let maybe_dmabuf = with_states(surface, |surface_data| {
                acquire_point.clone_from(
                    &surface_data
                        .cached_state
                        .get::<DrmSyncobjCachedState>()
                        .pending()
                        .acquire_point,
                );
                surface_data
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                        BufferAssignment::Removed => None,
                    })
            });

            if let Some(acquire_point) = acquire_point {
                if let Ok((blocker, source)) = acquire_point.generate_blocker() {
                    if let Some(client) = surface.client() {
                        let res = state.handle.insert_source(source, move |_, _, data| {
                            let dh = data.display_handle.clone();
                            data.client_compositor_state(&client)
                                .blocker_cleared(data, &dh);
                            Ok(())
                        });
                        if res.is_ok() {
                            add_blocker(surface, blocker);
                            return;
                        }
                    }
                }
            }

            if let Some(dmabuf) = maybe_dmabuf {
                if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                    if let Some(client) = surface.client() {
                        let res = state.handle.insert_source(source, move |_, _, data| {
                            let dh = data.display_handle.clone();
                            data.client_compositor_state(&client)
                                .blocker_cleared(data, &dh);
                            Ok(())
                        });
                        if res.is_ok() {
                            add_blocker(surface, blocker);
                        }
                    }
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.backend.early_import(surface);

        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        let root_id = root.id();

        if let Some(win_id) = self.surface_to_window.get(&root_id).copied() {
            if let Some(managed) = self.windows.get(&win_id) {
                managed.window.on_commit();
            }
            if &root == surface {
                let mut layout_changed = false;
                let buffer_offset = with_states(surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take()
                });
                if let Some(delta) = buffer_offset {
                    if let Ok(true) =
                        self.wm
                            .shift_floating_window(win_id, delta.x as f64, delta.y as f64)
                    {
                        layout_changed = true;
                    }
                }
                if !surface_has_buffer(surface) {
                    self.unmap_toplevel_surface(&root_id, true);
                } else {
                    let geo_size = self
                        .windows
                        .get(&win_id)
                        .map(|m| m.window.geometry().size)
                        .unwrap_or_default();
                    if geo_size.w > 0 && geo_size.h > 0 {
                        if let Ok(true) = self.wm.sync_client_size(
                            win_id,
                            f64::from(geo_size.w),
                            f64::from(geo_size.h),
                        ) {
                            layout_changed = true;
                        }
                    }
                    if layout_changed {
                        self.sync_wm_to_wayland();
                    }
                }
            }
        } else if let Some(pending) = self.pending_toplevels.get(&root_id) {
            let toplevel = pending.toplevel.clone();
            let requested_dec = pending.requested_decoration;
            let initial_max = pending.initial_maximize.clone();
            let initial_fs = pending.initial_fullscreen.clone();
            if !toplevel.is_initial_configure_sent() {
                let (app_id, title) = read_toplevel_metadata(toplevel.wl_surface());
                let dec_mode = requested_dec.unwrap_or_else(|| {
                    self.effective_decoration_mode(
                        (!app_id.is_empty()).then_some(app_id.as_str()),
                        (!title.is_empty()).then_some(title.as_str()),
                    )
                });
                let initial_size_and_state = if let Some(preferred_out) = initial_fs {
                    preferred_out
                        .or_else(|| self.primary_enabled_output())
                        .map(|o| self.output_logical_rect(&o))
                        .map(|r| (xdg_toplevel::State::Fullscreen, r))
                } else if let Some(preferred_out) = initial_max {
                    preferred_out
                        .or_else(|| self.primary_enabled_output())
                        .map(|o| self.workarea_for_output(&o))
                        .map(|r| (xdg_toplevel::State::Maximized, r))
                } else {
                    None
                };
                let initial_activated = !self.is_session_locked();
                toplevel.with_pending_state(|s| {
                    s.decoration_mode = Some(dec_mode);
                    if initial_activated {
                        s.states.set(xdg_toplevel::State::Activated);
                    }
                    if let Some((state_flag, rect)) = initial_size_and_state {
                        s.states.set(state_flag);
                        let w = (rect.width.round() as i32).max(1);
                        let h = (rect.height.round() as i32).max(1);
                        s.size = Some((w, h).into());
                    }
                });
                toplevel.send_configure();
            } else if &root == surface && surface_has_buffer(surface) {
                if let Some(pending_info) = self.pending_toplevels.remove(&root_id) {
                    self.map_new_toplevel(pending_info);
                }
            }
        }

        self.popups.commit(surface);
        if let Some(PopupKind::InputMethod(im_popup)) = self.popups.find_popup(surface) {
            self.unconstrain_im_popup(&im_popup);
        }

        if let CursorImageStatus::Surface(ref cursor_surf) = self.cursor_status {
            if cursor_surf == surface {
                with_states(surface, |states| {
                    if let Some(attrs) = states
                        .data_map
                        .get::<std::sync::Mutex<CursorImageAttributes>>()
                    {
                        let mut guard = lock_or_recover(attrs);
                        let delta = states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take();
                        if let Some(d) = delta {
                            guard.hotspot -= d;
                        }
                    }
                });
            }
        }

        if let Some(ref mut dnd_icon) = self.dnd_icon {
            if &dnd_icon.surface == surface {
                with_states(surface, |states| {
                    if let Some(delta) = states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take()
                    {
                        dnd_icon.offset += delta;
                    }
                });
            }
        }

        // Arrange layer surfaces first so size/anchors are computed before configuring.
        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let mut map = layer_map_for_output(&mo.output);
            if let Some(layer) = map
                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .cloned()
            {
                let arranged_changed = map.arrange();
                let initial_sent = with_states(layer.wl_surface(), |states| {
                    states
                        .data_map
                        .get::<LayerSurfaceData>()
                        .map(|d| lock_or_recover(d).initial_configure_sent)
                        .unwrap_or(true)
                });
                if !initial_sent {
                    layer.layer_surface().send_configure();
                } else {
                    layer.layer_surface().send_pending_configure();
                }
                drop(map);

                let kb_interactivity = layer.cached_state().keyboard_interactivity;
                let kb_focus = self.seat.get_keyboard().and_then(|kb| kb.current_focus());
                let kb_focused_this_layer = kb_focus
                    .as_ref()
                    .is_some_and(|f| &f.0 == layer.wl_surface());
                let exclusive_needs_focus = !self.is_session_locked()
                    && self.exclusive_keyboard_layer().as_ref().is_some_and(|ex| {
                        kb_focus.as_ref().is_none_or(|f| &f.0 != ex.wl_surface())
                    });
                if (arranged_changed
                    && !(kb_focused_this_layer
                        && kb_interactivity == KeyboardInteractivity::OnDemand))
                    || (!self.is_session_locked()
                        && kb_interactivity == KeyboardInteractivity::Exclusive
                        && !kb_focused_this_layer)
                    || (kb_focused_this_layer && kb_interactivity == KeyboardInteractivity::None)
                    || exclusive_needs_focus
                {
                    self.sync_wm_to_wayland();
                } else {
                    self.schedule_pointer_focus_update();
                }
                break;
            }
        }

        if let Some(PopupKind::Xdg(ref popup)) = self.popups.find_popup(surface) {
            if !popup.is_initial_configure_sent() {
                let _ = popup.send_configure();
            }
        }

        self.request_redraw_for_surface(surface);
    }
}

impl<B: BackendOps + 'static> ShmHandler for KansoState<B> {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl<B: BackendOps + 'static> OutputHandler for KansoState<B> {}

impl<B: BackendOps + 'static> SeatHandler for KansoState<B> {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = FocusTarget;
    type TouchFocus = FocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, target: Option<&FocusTarget>) {
        let dh = &self.display_handle;
        let is_lock_target = target.is_some_and(|t| self.is_lock_surface(&t.0));
        if self.is_session_locked() || is_lock_target {
            set_data_device_focus(dh, seat, None);
            set_primary_focus(dh, seat, None);
            let text_input = seat.text_input();
            text_input.leave();
            text_input.set_focus(None);
            return;
        }

        let focus = target.and_then(|t| dh.get_client(t.0.id()).ok());
        set_data_device_focus(dh, seat, focus.clone());
        set_primary_focus(dh, seat, focus);
        if self.active_keymap_owner != KeymapOwner::Physical
            && !seat.input_method().keyboard_grabbed()
        {
            self.handle.insert_idle(|state| {
                if !state.seat.input_method().keyboard_grabbed() {
                    state.ensure_physical_keymap_active();
                }
            });
        }
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_status = image;
        self.backend.request_redraw();
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, led_state: LedState) {
        self.backend.update_led_state(led_state);
    }
}

impl<B: BackendOps + 'static> TabletSeatHandler for KansoState<B> {
    type ToolFocus = FocusTarget;

    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.cursor_status = image;
        self.backend.request_redraw();
    }
}

impl<B: BackendOps + 'static> SelectionHandler for KansoState<B> {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        seat: Seat<Self>,
    ) {
        if self.is_session_locked() && source.is_some() {
            let dh = self.display_handle.clone();
            set_data_device_focus(&dh, &seat, None);
            set_primary_focus(&dh, &seat, None);
            // Smithay applies the client source right after `new_selection` returns, so defer
            // clearing lock-time selection changes onto the next event-loop idle callback.
            self.handle.insert_idle(move |state| {
                if state.is_session_locked() {
                    match ty {
                        SelectionTarget::Clipboard => {
                            clear_data_device_selection(&state.display_handle, &seat);
                        }
                        SelectionTarget::Primary => {
                            clear_primary_selection(&state.display_handle, &seat);
                        }
                    }
                }
            });
        }
    }

    fn send_selection(
        &mut self,
        _ty: SelectionTarget,
        _mime_type: String,
        _fd: std::os::unix::io::OwnedFd,
        _seat: Seat<Self>,
        _user_data: &Self::SelectionUserData,
    ) {
    }
}

impl<B: BackendOps + 'static> DataDeviceHandler for KansoState<B> {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl<B: BackendOps + 'static> WaylandDndGrabHandler for KansoState<B> {
    fn dnd_requested<S: smithay::input::dnd::Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: smithay::input::dnd::GrabType,
    ) {
        if self.is_session_locked() {
            self.dnd_icon = None;
            return;
        }
        self.dnd_icon = icon.map(|surface| DndIcon {
            surface,
            offset: (0, 0).into(),
        });

        match type_ {
            smithay::input::dnd::GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    return;
                };
                let Some(start_data) = pointer.grab_start_data() else {
                    return;
                };
                pointer.set_grab(
                    self,
                    smithay::input::dnd::DnDGrab::new_pointer(
                        &self.display_handle,
                        start_data,
                        source,
                        seat,
                    ),
                    serial,
                    Focus::Keep,
                );
            }
            smithay::input::dnd::GrabType::Touch => {
                let Some(touch) = seat.get_touch() else {
                    return;
                };
                let Some(start_data) = touch.grab_start_data() else {
                    return;
                };
                touch.set_grab(
                    self,
                    smithay::input::dnd::DnDGrab::new_touch(
                        &self.display_handle,
                        start_data,
                        source,
                        seat,
                    ),
                    serial,
                );
            }
        }
    }
}

impl<B: BackendOps + 'static> smithay::input::dnd::DndGrabHandler for KansoState<B> {
    fn dropped(
        &mut self,
        _target: Option<smithay::input::dnd::DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        self.dnd_icon = None;
    }
}

impl<B: BackendOps + 'static> PrimarySelectionHandler for KansoState<B> {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

impl<B: BackendOps + 'static> WlrDataControlHandler for KansoState<B> {
    fn data_control_state(&mut self) -> &mut WlrDataControlState {
        &mut self.wlr_data_control_state
    }
}

impl<B: BackendOps + 'static> ExtDataControlHandler for KansoState<B> {
    fn data_control_state(&mut self) -> &mut ExtDataControlState {
        &mut self.ext_data_control_state
    }
}

impl<B: BackendOps + 'static> XdgShellHandler for KansoState<B> {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        self.pending_toplevels.insert(
            key,
            PendingToplevel {
                toplevel: surface,
                requested_decoration: None,
                initial_maximize: None,
                initial_fullscreen: None,
                initial_minimize: false,
            },
        );
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        if let Err(err) = self.popups.track_popup(PopupKind::from(surface)) {
            warn!(error = %err, "failed tracking xdg popup");
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        if self.is_session_locked() && !self.is_lock_surface(&root) {
            let _ = PopupManager::dismiss_popup(&root, &kind);
            return;
        }
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            let _ = PopupManager::dismiss_popup(&root, &kind);
            return;
        };
        if !self.popup_root_can_grab(&root) {
            let _ = PopupManager::dismiss_popup(&root, &kind);
            return;
        }
        let Ok(mut grab) = self
            .popups
            .grab_popup(FocusTarget(root.clone()), kind, &seat, serial)
        else {
            return;
        };

        // Never overwrite an active zwp_input_method_keyboard_grab_v2 with PopupKeyboardGrab
        // (and never attach keyboard grabs to non-focusable layer shells).
        let can_take_kb_grab =
            !seat.input_method().keyboard_grabbed() && !self.is_non_focusable_layer(&root);
        if can_take_kb_grab {
            if let Some(keyboard) = seat.get_keyboard() {
                if keyboard.is_grabbed()
                    && !(keyboard.has_grab(serial)
                        || grab
                            .previous_serial()
                            .is_some_and(|prev| keyboard.has_grab(prev)))
                {
                    grab.ungrab(PopupUngrabStrategy::All);
                    return;
                }
                keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            }
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || grab
                        .previous_serial()
                        .is_some_and(|prev| pointer.has_grab(prev)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            self.last_pointer_hover = None;
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        self.active_popup_grab = Some(PopupGrabState {
            root,
            grab,
            has_keyboard_grab: can_take_kb_grab,
        });
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        if self.is_session_locked() {
            return;
        }
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            return;
        };
        let Some(pointer) = seat.get_pointer() else {
            return;
        };
        if !pointer.has_grab(serial) {
            return;
        }
        let Some(start_data) = pointer.grab_start_data() else {
            return;
        };
        let Some(win_id) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        else {
            return;
        };
        self.start_pointer_move_grab(win_id, &pointer, start_data, serial);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        if self.is_session_locked() {
            return;
        }
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            return;
        };
        let Some(pointer) = seat.get_pointer() else {
            return;
        };
        if !pointer.has_grab(serial) {
            return;
        }
        let Some(start_data) = pointer.grab_start_data() else {
            return;
        };
        let Some(win_id) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        else {
            return;
        };
        self.start_pointer_resize_grab(win_id, edges, &pointer, start_data, serial);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        if let Some(win_id) = self.surface_to_window.get(&key).copied() {
            if self.wm.window(win_id).is_some_and(|w| !w.maximized) {
                self.toggle_maximize_window(win_id);
            } else {
                surface.send_configure();
            }
        } else {
            if let Some(pending) = self.pending_toplevels.get_mut(&key) {
                pending.initial_maximize = Some(None);
            }
            if surface.is_initial_configure_sent() {
                if let Some(out) = self.primary_enabled_output() {
                    let wa = self.workarea_for_output(&out);
                    let w = (wa.width.round() as i32).max(1);
                    let h = (wa.height.round() as i32).max(1);
                    surface.with_pending_state(|s| {
                        s.states.set(xdg_toplevel::State::Maximized);
                        s.size = Some((w, h).into());
                    });
                }
                surface.send_pending_configure();
            }
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        if let Some(win_id) = self.surface_to_window.get(&key).copied() {
            if self.wm.window(win_id).is_some_and(|w| w.maximized) {
                self.toggle_maximize_window(win_id);
            } else {
                surface.send_configure();
            }
        } else {
            if let Some(pending) = self.pending_toplevels.get_mut(&key) {
                pending.initial_maximize = None;
            }
            if surface.is_initial_configure_sent() {
                surface.with_pending_state(|s| {
                    s.states.unset(xdg_toplevel::State::Maximized);
                    s.size = None;
                });
                surface.send_pending_configure();
            }
        }
    }

    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        wl_output: Option<wl_output::WlOutput>,
    ) {
        let key = surface.wl_surface().id();
        let target_out = wl_output.as_ref().and_then(Output::from_resource);
        if let Some(win_id) = self.surface_to_window.get(&key).copied() {
            if self.wm.window(win_id).is_some_and(|w| !w.fullscreen) {
                self.toggle_fullscreen_window(win_id, target_out);
            } else {
                surface.send_configure();
            }
        } else {
            if let Some(pending) = self.pending_toplevels.get_mut(&key) {
                pending.initial_fullscreen = Some(target_out.clone());
            }
            if surface.is_initial_configure_sent() {
                if let Some(out) = target_out.or_else(|| self.primary_enabled_output()) {
                    let rect = self.output_logical_rect(&out);
                    let w = (rect.width.round() as i32).max(1);
                    let h = (rect.height.round() as i32).max(1);
                    surface.with_pending_state(|s| {
                        s.states.set(xdg_toplevel::State::Fullscreen);
                        s.size = Some((w, h).into());
                    });
                }
                surface.send_pending_configure();
            }
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        if let Some(win_id) = self.surface_to_window.get(&key).copied() {
            if self.wm.window(win_id).is_some_and(|w| w.fullscreen) {
                self.toggle_fullscreen_window(win_id, None);
            } else {
                surface.send_configure();
            }
        } else {
            if let Some(pending) = self.pending_toplevels.get_mut(&key) {
                pending.initial_fullscreen = None;
            }
            if surface.is_initial_configure_sent() {
                surface.with_pending_state(|s| {
                    s.states.unset(xdg_toplevel::State::Fullscreen);
                    s.size = None;
                });
                surface.send_pending_configure();
            }
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        if let Some(win_id) = self.surface_to_window.get(&key).copied() {
            self.set_window_minimized(win_id, true);
        } else if let Some(pending) = self.pending_toplevels.get_mut(&key) {
            pending.initial_minimize = true;
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        self.pending_toplevels.remove(&key);
        self.unmap_toplevel_surface(&key, false);
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        self.handle_metadata_change(&surface, true);
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        self.handle_metadata_change(&surface, false);
    }

    fn ack_configure(&mut self, _surface: WlSurface, _configure: Configure) {}
}

impl<B: BackendOps + 'static> XdgDecorationHandler for KansoState<B> {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        let (app_id, title) = read_toplevel_metadata(toplevel.wl_surface());
        let mode = self.effective_decoration_mode(
            (!app_id.is_empty()).then_some(app_id.as_str()),
            (!title.is_empty()).then_some(title.as_str()),
        );
        if let Some(pending) = self.pending_toplevels.get_mut(&toplevel.wl_surface().id()) {
            pending.requested_decoration = Some(mode);
        }
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: zxdg_toplevel_decoration_v1::Mode) {
        let chosen = match mode {
            zxdg_toplevel_decoration_v1::Mode::ServerSide => {
                zxdg_toplevel_decoration_v1::Mode::ServerSide
            }
            _ => zxdg_toplevel_decoration_v1::Mode::ClientSide,
        };
        if let Some(pending) = self.pending_toplevels.get_mut(&toplevel.wl_surface().id()) {
            pending.requested_decoration = Some(chosen);
        }
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(chosen);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        let (app_id, title) = read_toplevel_metadata(toplevel.wl_surface());
        let mode = self.effective_decoration_mode(
            (!app_id.is_empty()).then_some(app_id.as_str()),
            (!title.is_empty()).then_some(title.as_str()),
        );
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn decoration_destroyed(&mut self, toplevel: ToplevelSurface) {
        if let Some(pending) = self.pending_toplevels.get_mut(&toplevel.wl_surface().id()) {
            pending.requested_decoration = None;
        }
    }
}

impl<B: BackendOps + 'static> WlrLayerShellHandler for KansoState<B> {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<wl_output::WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let Some(output) = wl_output
            .as_ref()
            .and_then(Output::from_resource)
            .or_else(|| self.primary_enabled_output())
        else {
            warn!(%namespace, "no active output for layer surface; closing");
            surface.send_close();
            return;
        };

        let layer_surface = LayerSurface::new(surface, namespace);
        let is_exclusive =
            layer_surface.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive;
        let mut map = layer_map_for_output(&output);
        if let Err(err) = map.map_layer(&layer_surface) {
            warn!(error = ?err, "failed mapping layer surface");
            return;
        }
        map.arrange();
        drop(map);
        if is_exclusive || self.exclusive_keyboard_layer().is_some() {
            self.sync_wm_to_wayland();
        } else {
            self.backend.request_redraw_output(&output);
        }
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        self.unconstrain_popup(&popup);
        if let Err(err) = self.popups.track_popup(PopupKind::from(popup)) {
            warn!(error = %err, "failed tracking layer popup");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        for mo in &self.outputs {
            let mut map = layer_map_for_output(&mo.output);
            let found = map
                .layers()
                .find(|l| l.layer_surface() == &surface)
                .cloned();
            if let Some(layer) = found {
                map.unmap_layer(&layer);
                map.arrange();
                drop(map);
                self.sync_wm_to_wayland();
                return;
            }
        }
    }
}

impl<B: BackendOps + 'static> KansoState<B> {
    fn root_and_subsurface_offset(surface: &WlSurface) -> (WlSurface, Point<i32, Logical>) {
        let mut current = surface.clone();
        let mut offset: Point<i32, Logical> = (0, 0).into();
        for _ in 0..32 {
            let Some(parent) = get_parent(&current) else {
                break;
            };
            let step = with_states(&current, |states| {
                states
                    .cached_state
                    .get::<SubsurfaceCachedState>()
                    .current()
                    .location
            });
            offset += step;
            current = parent;
        }
        (current, offset)
    }

    fn fractional_scale_for_surface(&self, surface: &WlSurface) -> f64 {
        let root = self.resolve_root_surface(surface);
        if let Some(win_id) = self.surface_to_window.get(&root.id()).copied() {
            if let Some(out) = self.output_for_window(win_id) {
                return out.current_scale().fractional_scale();
            }
        }
        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let map = layer_map_for_output(&mo.output);
            if map
                .layer_for_surface(&root, WindowSurfaceType::ALL)
                .is_some()
            {
                return mo.output.current_scale().fractional_scale();
            }
        }
        self.primary_enabled_output()
            .map(|o| o.current_scale().fractional_scale())
            .unwrap_or(1.0)
    }

    fn handle_metadata_change(&mut self, surface: &ToplevelSurface, is_app_id: bool) {
        let key = surface.wl_surface().id();
        let Some(win_id) = self.surface_to_window.get(&key).copied() else {
            return;
        };
        let prev_focus = self.wm.focused_window();
        let prev_rule_state = self
            .wm
            .window(win_id)
            .map(|w| (w.workspace, w.always_on_top, w.decoration, w.inhibit_idle));
        let (app_id, title) = read_toplevel_metadata(surface.wl_surface());
        if is_app_id {
            let _ = self.wm.update_window_app_id(win_id, app_id.clone());
        } else {
            let _ = self.wm.update_window_title(win_id, title.clone());
        }
        if let Some(managed) = self.windows.get(&win_id) {
            if let Some(ref ext) = managed.ext_foreign_handle {
                if is_app_id {
                    ext.send_app_id(&app_id);
                } else {
                    ext.send_title(&title);
                }
                ext.send_done();
            }
        }
        let next_focus = self.wm.focused_window();
        let next_rule_state = self
            .wm
            .window(win_id)
            .map(|w| (w.workspace, w.always_on_top, w.decoration, w.inhibit_idle));
        if prev_focus != next_focus || prev_rule_state != next_rule_state {
            self.sync_wm_to_wayland();
        } else if let Some(wm_state) = self.wm.window(win_id).cloned() {
            let out = self.output_by_name(wm_state.output.as_str());
            let activated = !self.is_session_locked() && next_focus == Some(win_id);
            self.wlr_foreign_toplevel_state
                .sync_toplevel(&wm_state, out.as_ref(), activated);
        }
    }

    pub fn refresh_popup_grab(&mut self) {
        let Some(grab_state) = self.active_popup_grab.take() else {
            return;
        };
        if !grab_state.grab.has_ended() {
            self.active_popup_grab = Some(grab_state);
            return;
        }
        self.last_pointer_hover = None;
        if grab_state.has_keyboard_grab {
            if let Some(kb) = self.seat.get_keyboard() {
                if kb.is_grabbed()
                    && (kb.has_grab(grab_state.grab.serial())
                        || grab_state
                            .grab
                            .previous_serial()
                            .is_some_and(|prev| kb.has_grab(prev)))
                {
                    kb.unset_grab(self);
                }
            }
        }
    }

    pub(crate) fn dismiss_active_popup_grab(&mut self) {
        let Some(mut grab_state) = self.active_popup_grab.take() else {
            return;
        };
        let _ = grab_state.grab.ungrab(PopupUngrabStrategy::All);
        if grab_state.has_keyboard_grab {
            if let Some(kb) = self.seat.get_keyboard() {
                if kb.is_grabbed()
                    && (kb.has_grab(grab_state.grab.serial())
                        || grab_state
                            .grab
                            .previous_serial()
                            .is_some_and(|prev| kb.has_grab(prev)))
                {
                    kb.unset_grab(self);
                }
            }
        }
        let serial = SERIAL_COUNTER.next_serial();
        let now = InputTime::now();
        let pointer = self.pointer.clone();
        if pointer.is_grabbed()
            && (pointer.has_grab(grab_state.grab.serial())
                || grab_state
                    .grab
                    .previous_serial()
                    .is_some_and(|prev| pointer.has_grab(prev)))
        {
            self.last_pointer_hover = None;
            pointer.unset_grab(self, serial, now);
        }
    }

    fn is_non_focusable_layer(&self, root: &WlSurface) -> bool {
        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let map = layer_map_for_output(&mo.output);
            if let Some(layer) = map.layer_for_surface(root, WindowSurfaceType::TOPLEVEL) {
                return !layer.can_receive_keyboard_focus();
            }
        }
        false
    }

    fn popup_root_can_grab(&self, root: &WlSurface) -> bool {
        if self.is_session_locked() {
            return self.is_lock_surface(root);
        }
        if self.exclusive_keyboard_layer().is_some() {
            if self.surface_to_window.contains_key(&root.id()) {
                return false;
            }
            for mo in &self.outputs {
                if !mo.enabled {
                    continue;
                }
                let map = layer_map_for_output(&mo.output);
                if let Some(layer) = map.layer_for_surface(root, WindowSurfaceType::TOPLEVEL) {
                    return layer.layer() == Layer::Overlay
                        || layer.cached_state().keyboard_interactivity
                            == KeyboardInteractivity::Exclusive;
                }
            }
            return false;
        }
        if let Some(win_id) = self.surface_to_window.get(&root.id()).copied() {
            return self.wm.focused_window() == Some(win_id);
        }
        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let map = layer_map_for_output(&mo.output);
            if map
                .layer_for_surface(root, WindowSurfaceType::TOPLEVEL)
                .is_some()
            {
                return true;
            }
        }
        false
    }

    fn active_on_demand_layer(&mut self) -> Option<LayerSurface> {
        let valid = self.on_demand_layer_focus.as_ref().is_some_and(|layer| {
            layer.alive()
                && layer.cached_state().keyboard_interactivity == KeyboardInteractivity::OnDemand
                && self.outputs.iter().filter(|mo| mo.enabled).any(|mo| {
                    layer_map_for_output(&mo.output)
                        .layers()
                        .any(|l| l == layer)
                })
        });
        if valid {
            self.on_demand_layer_focus.clone()
        } else {
            self.on_demand_layer_focus = None;
            None
        }
    }

    fn surface_global_origin(&self, surface: &WlSurface) -> Option<Point<f64, Logical>> {
        if !surface.alive() {
            return None;
        }
        let (root, sub_offset) = Self::root_and_subsurface_offset(surface);

        if let Some(win_id) = self.surface_to_window.get(&root.id()).copied() {
            let managed = self.windows.get(&win_id)?;
            let mapped_loc = self.space.element_location(&managed.window)?;
            let base = self
                .wm
                .window(win_id)
                .map(|w| Point::from((w.rect.x, w.rect.y)))
                .unwrap_or_else(|| mapped_loc.to_f64());
            let geo_loc = managed.window.geometry().loc.to_f64();
            return Some(base - geo_loc + sub_offset.to_f64());
        }

        if self.power.is_locked() {
            for mo in &self.outputs {
                if mo.enabled
                    && mo
                        .lock_surface
                        .as_ref()
                        .is_some_and(|l| l.wl_surface() == &root)
                {
                    let out_loc = self
                        .space
                        .output_geometry(&mo.output)
                        .map(|g| g.loc)
                        .unwrap_or_else(|| mo.output.current_location());
                    return Some(out_loc.to_f64() + sub_offset.to_f64());
                }
            }
        }

        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let out_loc = self
                .space
                .output_geometry(&mo.output)
                .map(|g| g.loc)
                .unwrap_or_else(|| mo.output.current_location());
            let map = layer_map_for_output(&mo.output);
            if let Some(layer) = map.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL) {
                if let Some(layer_geo) = map.layer_geometry(layer) {
                    return Some((out_loc + layer_geo.loc + sub_offset).to_f64());
                }
            }
        }
        None
    }

    fn im_popup_parent_bounds(&self, surface: &ImPopupSurface) -> Option<ImPopupParentBounds> {
        let parent = surface.get_parent()?;
        let (root, sub_offset) = Self::root_and_subsurface_offset(&parent.surface);

        if let Some(win_id) = self.surface_to_window.get(&root.id()).copied() {
            let managed = self.windows.get(&win_id)?;
            let win_loc = self.space.element_location(&managed.window)?;
            let out_geo = self
                .output_for_window(win_id)
                .and_then(|o| self.space.output_geometry(&o))?;
            let surface_origin = win_loc - managed.window.geometry().loc;
            return Some(ImPopupParentBounds {
                output_geo: out_geo,
                surface_origin,
                sub_offset,
            });
        }

        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let Some(out_geo) = self.space.output_geometry(&mo.output) else {
                continue;
            };
            let map = layer_map_for_output(&mo.output);
            if let Some(layer) = map.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL) {
                if let Some(layer_geo) = map.layer_geometry(layer) {
                    return Some(ImPopupParentBounds {
                        output_geo: out_geo,
                        surface_origin: out_geo.loc + layer_geo.loc,
                        sub_offset,
                    });
                }
            }
        }
        None
    }

    fn unconstrain_im_popup(&self, surface: &ImPopupSurface) {
        let text_rect = surface.text_input_rectangle();
        let mut loc = Point::from((text_rect.loc.x, text_rect.loc.y + text_rect.size.h));
        let popup_size = with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .and_then(|d| lock_or_recover(d).surface_size())
                .unwrap_or_default()
        });

        if let Some(ImPopupParentBounds {
            output_geo: out_geo,
            surface_origin,
            sub_offset,
        }) = self.im_popup_parent_bounds(surface)
        {
            let cursor_origin = surface_origin + sub_offset;
            let mut gx = cursor_origin.x + loc.x;
            let mut gy = cursor_origin.y + loc.y;
            let out_right = out_geo.loc.x + out_geo.size.w;
            let out_bottom = out_geo.loc.y + out_geo.size.h;
            if gx + popup_size.w > out_right {
                gx = (out_right - popup_size.w).max(out_geo.loc.x);
            }
            if gx < out_geo.loc.x {
                gx = out_geo.loc.x;
            }
            if gy + popup_size.h > out_bottom {
                let above_y = cursor_origin.y + text_rect.loc.y - popup_size.h;
                if above_y >= out_geo.loc.y {
                    gy = above_y;
                } else {
                    gy = (out_bottom - popup_size.h).max(out_geo.loc.y);
                }
            }
            if gy < out_geo.loc.y {
                gy = out_geo.loc.y;
            }
            loc = Point::from((gx - surface_origin.x, gy - surface_origin.y));
        }
        surface.set_location(loc);
    }
}

impl<B: BackendOps + 'static> FractionalScaleHandler for KansoState<B> {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self.fractional_scale_for_surface(&surface);
        with_states(&surface, |states| {
            with_fractional_scale(states, |fs| fs.set_preferred_scale(scale));
        });
    }
}

impl<B: BackendOps + 'static> XdgActivationHandler for KansoState<B> {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        if self.is_session_locked() {
            return false;
        }
        let Some((serial, seat_res)) = data.serial else {
            return true;
        };
        let Some(seat) = Seat::<Self>::from_resource(&seat_res) else {
            return false;
        };
        if seat != self.seat {
            return false;
        }
        let kb_enter = self.seat.get_keyboard().and_then(|k| k.last_enter());
        let ptr_enter = self.seat.get_pointer().and_then(|p| p.last_enter());
        let touch_down = self.seat.get_touch().and_then(|t| t.last_down());
        [kb_enter, ptr_enter, touch_down]
            .into_iter()
            .flatten()
            .any(|last| serial.is_no_older_than(&last))
    }

    fn request_activation(
        &mut self,
        _token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if self.is_session_locked() {
            return;
        }
        if token_data.timestamp.elapsed().as_secs() < 10 {
            let mut root = surface;
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(win_id) = self.surface_to_window.get(&root.id()).copied() {
                let prev_ws = self.wm.active_workspace().get();
                if self.wm.focus_window(win_id).is_ok() {
                    self.sync_wm_to_wayland();
                    self.broadcast_workspace_change_if_needed(prev_ws);
                }
            }
        }
    }
}

impl<B: BackendOps + 'static> SessionLockHandler for KansoState<B> {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        if self.is_session_locked() {
            debug!("rejecting competing session lock request while already locked");
            drop(confirmation);
            return;
        }
        self.fail_inactive_screencopy_frames();
        for output in self.screencopy_state.pending_outputs() {
            self.screencopy_state.fail_output_frames(&output);
        }
        self.dismiss_active_popup_grab();
        self.on_demand_layer_focus = None;
        self.dnd_icon = None;
        self.cursor_position_hint = None;
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(kb) = self.seat.get_keyboard() {
            kb.set_focus(self, None, serial);
            kb.unset_grab(self);
        }
        let now = InputTime::now();
        let pointer = self.pointer.clone();
        pointer.unset_grab(self, serial, now);
        self.last_pointer_hover = None;
        let loc = pointer.current_location();
        pointer.motion(
            self,
            None,
            &smithay::input::pointer::MotionEvent {
                location: loc,
                serial,
                time: now,
            },
        );
        pointer.frame(self);
        if let Some(touch) = self.seat.get_touch() {
            touch.unset_grab(self);
            touch.cancel(self);
        }
        let text_input = self.seat.text_input();
        text_input.leave();
        text_input.set_focus(None);
        let dh = self.display_handle.clone();
        let seat = self.seat.clone();
        set_data_device_focus(&dh, &seat, None);
        set_primary_focus(&dh, &seat, None);
        self.keybind_tracker.reset();
        self.ensure_physical_keymap_active();
        confirmation.lock();
        self.handle_power_event(PowerEvent::SessionLocked);
        self.fail_inactive_screencopy_frames();
        self.sync_wm_to_wayland();
    }

    fn unlock(&mut self) {
        for mo in &mut self.outputs {
            mo.lock_surface = None;
        }
        self.pending_session_locker = None;
        self.power.reap_lock_child();
        self.handle_power_event(PowerEvent::SessionUnlocked);
        self.sync_wm_to_wayland();
    }

    fn new_surface(&mut self, surface: LockSurface, output: wl_output::WlOutput) {
        let Some(out) = Output::from_resource(&output) else {
            return;
        };
        let rect = self.output_logical_rect(&out);
        let size: Size<u32, Logical> = (
            rect.width.round().max(1.0) as u32,
            rect.height.round().max(1.0) as u32,
        )
            .into();
        surface.with_pending_state(|s| {
            s.size = Some(size);
        });
        surface.send_configure();

        if let Some(managed) = self.outputs.iter_mut().find(|mo| mo.output == out) {
            managed.lock_surface = Some(surface);
        }
        self.sync_wm_to_wayland();
    }
}

impl<B: BackendOps + 'static> IdleNotifierHandler for KansoState<B> {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.idle_notifier_state
    }
}

impl<B: BackendOps + 'static> IdleInhibitHandler for KansoState<B> {
    fn inhibit(&mut self, surface: WlSurface) {
        let id = surface.id();
        let entry = self.idle_inhibit_surfaces.entry(id).or_insert((surface, 0));
        entry.1 = entry.1.saturating_add(1);
        self.reconcile_idle_inhibition();
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        let id = surface.id();
        if let Some(entry) = self.idle_inhibit_surfaces.get_mut(&id) {
            entry.1 = entry.1.saturating_sub(1);
            if entry.1 == 0 {
                self.idle_inhibit_surfaces.remove(&id);
            }
        }
        self.reconcile_idle_inhibition();
    }
}

impl<B: BackendOps + 'static> PointerConstraintsHandler for KansoState<B> {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        if self.is_session_locked() {
            return;
        }
        let Some(focus) = pointer.current_focus() else {
            return;
        };
        if focus.wl_surface().as_deref() == Some(surface) {
            with_pointer_constraint(surface, pointer, |constraint| {
                if let Some(c) = constraint {
                    c.activate();
                }
            });
        }
    }

    fn remove_constraint(
        &mut self,
        _surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        constraint_remove: ConstraintRemove,
    ) {
        let Some((hint_surface, hint_location)) = self.cursor_position_hint.take() else {
            return;
        };
        if let ConstraintRemove::Destroyed(PointerConstraint::Locked(_)) = constraint_remove {
            if let Some(origin) = self.surface_global_origin(&hint_surface) {
                pointer.set_location(origin + hint_location);
            }
        }
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let active = with_pointer_constraint(surface, pointer, |c| {
            c.is_some_and(|constraint| constraint.is_active())
        });
        if active {
            self.cursor_position_hint = Some((surface.clone(), location));
        }
    }
}

impl<B: BackendOps + 'static> KeyboardShortcutsInhibitHandler for KansoState<B> {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        if self.is_session_locked() {
            return;
        }
        inhibitor.activate();
    }
}

impl<B: BackendOps + 'static> TextInputActivation for KansoState<B> {}

impl<B: BackendOps + 'static> KansoState<B> {
    fn update_im_popup_scale_and_position(&self, surface: &ImPopupSurface) {
        let scale = surface
            .get_parent()
            .map(|p| self.fractional_scale_for_surface(&p.surface))
            .unwrap_or_else(|| {
                self.primary_enabled_output()
                    .map(|o| o.current_scale().fractional_scale())
                    .unwrap_or(1.0)
            });
        with_states(surface.wl_surface(), |states| {
            with_fractional_scale(states, |fs| fs.set_preferred_scale(scale));
        });
        self.unconstrain_im_popup(surface);
    }
}

impl<B: BackendOps + 'static> InputMethodHandler for KansoState<B> {
    fn new_popup(&mut self, surface: ImPopupSurface) {
        self.update_im_popup_scale_and_position(&surface);
        if let Err(err) = self.popups.track_popup(PopupKind::from(surface)) {
            warn!(error = %err, "failed tracking input method popup");
        }
    }

    fn dismiss_popup(&mut self, surface: ImPopupSurface) {
        if let Some(parent_surface) = surface.get_parent().map(|p| p.surface.clone()) {
            let _ = PopupManager::dismiss_popup(&parent_surface, &PopupKind::from(surface));
        }
    }

    fn popup_repositioned(&mut self, surface: ImPopupSurface) {
        self.update_im_popup_scale_and_position(&surface);
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        let (root, _) = Self::root_and_subsurface_offset(parent);
        if let Some(managed) = self
            .surface_to_window
            .get(&root.id())
            .and_then(|id| self.windows.get(id))
        {
            return managed.window.geometry();
        }
        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let map = layer_map_for_output(&mo.output);
            if let Some(layer) = map.layer_for_surface(
                &root,
                WindowSurfaceType::TOPLEVEL | WindowSurfaceType::SUBSURFACE,
            ) {
                if let Some(geo) = map.layer_geometry(layer) {
                    return Rectangle::from_size(geo.size);
                }
            }
        }
        Rectangle::default()
    }
}

impl<B: BackendOps + 'static> ForeignToplevelListHandler for KansoState<B> {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list_state
    }
}

impl<B: BackendOps + 'static> WlrForeignToplevelHandler for KansoState<B> {
    fn wlr_foreign_toplevel_state(&mut self) -> &mut WlrForeignToplevelManagerState {
        &mut self.wlr_foreign_toplevel_state
    }

    fn wlr_activate_window(&mut self, id: WindowId) {
        if self.is_session_locked() {
            return;
        }
        let prev_ws = self.wm.active_workspace().get();
        if self.wm.focus_window(id).is_ok() {
            self.sync_wm_to_wayland();
            self.broadcast_workspace_change_if_needed(prev_ws);
        }
    }

    fn wlr_close_window(&mut self, id: WindowId) {
        if self.is_session_locked() {
            return;
        }
        self.close_window(id);
    }

    fn wlr_set_maximized(&mut self, id: WindowId, maximized: bool) {
        if self.is_session_locked() {
            return;
        }
        let current = self.wm.window(id).map(|w| w.maximized);
        if current == Some(!maximized) {
            self.toggle_maximize_window(id);
        }
    }

    fn wlr_set_minimized(&mut self, id: WindowId, minimized: bool) {
        if self.is_session_locked() {
            return;
        }
        self.set_window_minimized(id, minimized);
    }

    fn wlr_set_fullscreen(&mut self, id: WindowId, fullscreen: bool, output: Option<Output>) {
        if self.is_session_locked() {
            return;
        }
        let current = self.wm.window(id).map(|w| w.fullscreen);
        if current == Some(!fullscreen) {
            self.toggle_fullscreen_window(id, output);
        }
    }
}

impl<B: BackendOps + 'static> ScreencopyHandler for KansoState<B> {
    fn screencopy_state(&mut self) -> &mut ScreencopyManagerState {
        &mut self.screencopy_state
    }

    fn screencopy_output_is_active(&self, output: &Output) -> bool {
        if self.is_session_locked() {
            return false;
        }
        self.outputs.iter().any(|mo| {
            &mo.output == output && mo.enabled && mo.dpms_on && mo.output.current_mode().is_some()
        })
    }

    fn screencopy_frame_queued(&mut self, output: &Output) {
        if self.is_session_locked() {
            self.fail_inactive_screencopy_frames();
            return;
        }
        self.backend.request_redraw_output(output);
    }
}

impl<B: BackendOps + 'static> SecurityContextHandler for KansoState<B> {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        if let Err(err) = self.handle.insert_source(source, move |stream, _, state| {
            let client_state = Arc::new(ClientState::sandboxed(context.clone()));
            if let Err(err) = state.display_handle.insert_client(stream, client_state) {
                warn!(error = %err, "failed inserting sandboxed Wayland client");
            }
        }) {
            warn!(error = %err, "failed registering security context listener source");
        }
    }
}

/// Update `wl_surface` fractional scale for surfaces mapped on `output`.
#[allow(dead_code)]
pub fn update_window_output_scales<B: BackendOps + 'static>(
    state: &KansoState<B>,
    output: &Output,
) {
    let scale = output.current_scale().fractional_scale();
    for win in state.space.elements() {
        if state.space.outputs_for_element(win).contains(output) {
            win.with_surfaces(|surface, states| {
                with_fractional_scale(states, |fs| fs.set_preferred_scale(scale));
                let _ = surface;
            });
        }
    }
}

/// Helper to create a Wayland [`Output`] after computing its scale and logical layout via [`OutputPolicyEngine`].
pub fn build_output_from_snapshot(
    snapshot: &ConnectorSnapshot,
    scale: f64,
    logical_pos: Point<i32, Logical>,
    phys_size_mm: (i32, i32),
    subpixel: Subpixel,
    transform: smithay::utils::Transform,
) -> Output {
    let mode = smithay::output::Mode {
        size: (
            snapshot.preferred_width as i32,
            snapshot.preferred_height as i32,
        )
            .into(),
        refresh: snapshot.preferred_refresh_mhz as i32,
    };

    // Never log or expose raw monitor descriptions or EDID serials.
    let output = Output::new(
        snapshot.name.clone(),
        smithay::output::PhysicalProperties {
            size: phys_size_mm.into(),
            subpixel,
            make: "Kanso".into(),
            model: if snapshot.is_internal {
                "Internal".into()
            } else {
                "External".into()
            },
            serial_number: "Unknown".into(),
        },
    );

    output.set_preferred(mode);
    output.change_current_state(
        Some(mode),
        Some(transform),
        Some(smithay::output::Scale::Fractional(scale)),
        Some(logical_pos),
    );
    output
}

fn set_or_unset_state(states: &mut ToplevelStateSet, flag: xdg_toplevel::State, active: bool) {
    if active {
        states.set(flag);
    } else {
        states.unset(flag);
    }
}

fn effective_extra_env(config: &ValidatedConfig) -> BTreeMap<String, String> {
    let mut extra = config.config.env.clone();
    extra
        .entry("XCURSOR_THEME".to_string())
        .or_insert_with(|| config.config.general.cursor_theme.clone());
    extra
        .entry("XCURSOR_SIZE".to_string())
        .or_insert_with(|| config.config.general.cursor_size.to_string());
    extra
}

pub(crate) fn should_hold_sleep_delay_lock(locked: bool, lock_cmd: Option<&str>) -> bool {
    !locked && lock_cmd.is_some_and(|s| !s.trim().is_empty())
}

fn probe_initial_lid_closed() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc/acpi/button/lid") else {
        return false;
    };
    for entry in entries.flatten() {
        let state_path = entry.path().join("state");
        if let Ok(content) = std::fs::read_to_string(&state_path) {
            if content.to_ascii_lowercase().contains("closed") {
                return true;
            }
        }
    }
    false
}

fn load_output_mode_state_file(raw: &str) -> Option<OutputMode> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = expand_path(trimmed);
    let content = std::fs::read_to_string(&path).ok()?;
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
        if let Some(mode_str) = val.get("mode").and_then(|v| v.as_str()) {
            return parse_output_mode_str(mode_str);
        }
        if let Some(mode_str) = val.as_str() {
            return parse_output_mode_str(mode_str);
        }
    }
    parse_output_mode_str(&content)
}

fn save_output_mode_state_file(raw: &str, mode: OutputMode) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let path = expand_path(trimmed);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                warn!(path = %parent.display(), error = %err, "failed creating output state_file directory");
                return;
            }
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output-state");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    let payload = format!(
        "{}\n",
        serde_json::json!({ "mode": output_mode_name(mode) })
    );
    if let Err(err) = std::fs::write(&tmp_path, payload.as_bytes()) {
        warn!(path = %tmp_path.display(), error = %err, "failed writing temporary output state file");
        return;
    }
    if let Err(err) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        warn!(path = %path.display(), error = %err, "failed persisting output state_file");
    }
}

delegate_dispatch2!(@<B: BackendOps + 'static> KansoState<B>);

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    use kanso_config::load_from_str;
    use kanso_core::PowerState;
    use smithay::backend::renderer::pixman::PixmanRenderer;
    use smithay::reexports::calloop::EventLoop;
    use smithay::utils::Transform;

    use super::*;
    use crate::compositor::backend::headless::HeadlessBackend;
    use crate::compositor::render::CursorCache;

    struct TempFileGuard(PathBuf);
    impl TempFileGuard {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id())))
        }
    }
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn init_state_from_toml(
        toml_text: &str,
        config_path: Option<PathBuf>,
    ) -> Result<
        (
            EventLoop<'static, KansoState<HeadlessBackend>>,
            KansoState<HeadlessBackend>,
        ),
        String,
    > {
        let event_loop: EventLoop<'static, KansoState<HeadlessBackend>> =
            EventLoop::try_new().map_err(|e| e.to_string())?;
        let display: Display<KansoState<HeadlessBackend>> =
            Display::new().map_err(|e| e.to_string())?;
        let path_ref = config_path
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new("test.toml"));
        let config = load_from_str(toml_text, path_ref).map_err(|errs| format!("{errs:?}"))?;
        let renderer = PixmanRenderer::new().map_err(|e| e.to_string())?;
        let cursor_cache = CursorCache::new("default", 24);
        let state = KansoState::init(
            display,
            event_loop.handle(),
            HeadlessBackend {
                renderer,
                cursor_cache,
            },
            config,
            config_path,
            false,
            false,
        )?;
        Ok((event_loop, state))
    }

    fn push_output(
        state: &mut KansoState<HeadlessBackend>,
        name: &str,
        is_internal: bool,
        dpms_on: bool,
    ) {
        let snapshot = ConnectorSnapshot {
            name: name.to_string(),
            is_internal,
            preferred_width: 1920,
            preferred_height: 1080,
            preferred_refresh_mhz: 60_000,
        };
        let output = build_output_from_snapshot(
            &snapshot,
            1.0,
            (0, 0).into(),
            (0, 0),
            Subpixel::Unknown,
            Transform::Normal,
        );
        state.space.map_output(&output, (0, 0));
        state.outputs.push(ManagedOutput {
            output,
            global: None,
            enabled: true,
            dpms_on,
            is_internal,
            snapshot,
            lock_surface: None,
        });
    }

    #[test]
    fn has_external_output_detects_non_internal_outputs() -> Result<(), String> {
        let (_loop, mut state) = init_state_from_toml("", None)?;
        assert!(!state.has_external_output());

        push_output(&mut state, "eDP-1", true, true);
        assert!(!state.has_external_output());

        push_output(&mut state, "DP-1", false, true);
        assert!(state.has_external_output());

        state.shutdown_services();
        Ok(())
    }

    #[test]
    fn lid_closed_resume_without_external_output_suppresses_wake_and_skips_hook(
    ) -> Result<(), String> {
        let marker = TempFileGuard::new("kanso-wake-hook-skip");
        let _ = std::fs::remove_file(&marker.0);
        let toml = format!(
            "[outputs]\nbefore_wake_hook = \"printf ran > '{}'\"\n",
            marker.0.display()
        );
        let (mut event_loop, mut state) = init_state_from_toml(&toml, None)?;
        state.logind = Some(LogindBridge::new_for_test(&event_loop.handle(), false));
        push_output(&mut state, "eDP-1", true, true);

        state.handle_power_event(PowerEvent::BeforeSleep);
        state.handle_power_event(PowerEvent::SessionLocked);
        assert_eq!(state.power.state(), PowerState::LockedAndBlanked);
        assert!(!state.outputs[0].dpms_on);

        state.lid_closed = true;
        state.handle_logind_event(LogindEvent::PrepareForSleep(false));

        assert_eq!(state.power.state(), PowerState::LockedAndBlanked);
        assert!(!state.power.is_dpms_on());
        assert!(!state.outputs[0].dpms_on);

        // Give any hypothetical background hook thread time to run and dispatch the loop.
        thread::sleep(Duration::from_millis(50));
        let _ = event_loop.dispatch(Some(Duration::from_millis(10)), &mut state);
        assert!(
            !marker.0.exists(),
            "before_wake_hook must not be spawned when lid is closed without external outputs"
        );

        state.shutdown_services();
        Ok(())
    }

    #[test]
    fn lid_closed_resume_with_external_output_allows_wake() -> Result<(), String> {
        let (_loop, mut state) = init_state_from_toml("", None)?;
        push_output(&mut state, "eDP-1", true, true);
        push_output(&mut state, "DP-1", false, true);

        state.handle_power_event(PowerEvent::BeforeSleep);
        state.handle_power_event(PowerEvent::SessionLocked);
        assert_eq!(state.power.state(), PowerState::LockedAndBlanked);
        assert!(!state.outputs[1].dpms_on);

        state.lid_closed = true;
        state.handle_logind_event(LogindEvent::PrepareForSleep(false));

        assert_eq!(state.power.state(), PowerState::Locked);
        assert!(state.power.is_dpms_on());
        assert!(state.outputs[1].dpms_on);

        state.shutdown_services();
        Ok(())
    }

    #[test]
    fn should_hold_sleep_delay_lock_requires_unlocked_and_non_empty_lock_cmd() {
        assert!(!should_hold_sleep_delay_lock(false, None));
        assert!(!should_hold_sleep_delay_lock(false, Some("")));
        assert!(!should_hold_sleep_delay_lock(false, Some("   \t ")));
        assert!(should_hold_sleep_delay_lock(false, Some("hyprlock")));
        assert!(!should_hold_sleep_delay_lock(true, Some("hyprlock")));
        assert!(!should_hold_sleep_delay_lock(true, None));
    }

    #[test]
    fn delay_lock_skipped_when_locked_or_lock_cmd_unset_and_reacquired_on_unlock(
    ) -> Result<(), String> {
        // Case 1: lock_cmd set -> acquired when unlocked, released on lock, skipped on resume while
        // locked, and re-acquired when unlocked.
        let (event_loop, mut state) =
            init_state_from_toml("[idle]\nlock_cmd = \"hyprlock\"\n", None)?;
        let initial_wants = state.wants_sleep_delay_lock();
        assert!(initial_wants);
        state.logind = Some(LogindBridge::new_for_test(
            &event_loop.handle(),
            initial_wants,
        ));
        assert!(state
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        state.handle_power_event(PowerEvent::SessionLocked);
        assert!(!state.wants_sleep_delay_lock());
        assert!(!state
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        state.handle_logind_event(LogindEvent::PrepareForSleep(false));
        assert!(
            !state
                .logind
                .as_mut()
                .is_some_and(LogindBridge::has_active_delay_lock),
            "delay lock must stay unacquired on resume while session is locked"
        );

        state.handle_power_event(PowerEvent::SessionUnlocked);
        assert!(state.wants_sleep_delay_lock());
        assert!(
            state
                .logind
                .as_mut()
                .is_some_and(LogindBridge::has_active_delay_lock),
            "delay lock must be re-acquired upon unlocking when lock_cmd is configured"
        );
        state.shutdown_services();

        // Case 2: lock_cmd unset -> never acquires delay lock on start, resume, or unlock.
        let (event_loop2, mut state2) = init_state_from_toml("", None)?;
        let initial_wants2 = state2.wants_sleep_delay_lock();
        assert!(!initial_wants2);
        state2.logind = Some(LogindBridge::new_for_test(
            &event_loop2.handle(),
            initial_wants2,
        ));
        assert!(!state2
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        state2.handle_logind_event(LogindEvent::PrepareForSleep(false));
        assert!(!state2
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        state2.handle_power_event(PowerEvent::SessionLocked);
        state2.handle_power_event(PowerEvent::SessionUnlocked);
        assert!(!state2
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));
        state2.shutdown_services();

        Ok(())
    }

    #[test]
    fn config_hot_reload_syncs_sleep_delay_lock() -> Result<(), String> {
        let cfg_file = TempFileGuard::new("kanso-reload-delay-lock.toml");
        std::fs::write(&cfg_file.0, "[idle]\nlock_cmd = \"hyprlock\"\n")
            .map_err(|e| e.to_string())?;

        let (event_loop, mut state) = init_state_from_toml(
            "[idle]\nlock_cmd = \"hyprlock\"\n",
            Some(cfg_file.0.clone()),
        )?;
        let initial_wants = state.wants_sleep_delay_lock();
        state.logind = Some(LogindBridge::new_for_test(
            &event_loop.handle(),
            initial_wants,
        ));
        assert!(state
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        // Clearing lock_cmd on hot-reload releases the delay lock.
        std::fs::write(&cfg_file.0, "[idle]\n").map_err(|e| e.to_string())?;
        state.reload_config()?;
        assert!(!state.wants_sleep_delay_lock());
        assert!(!state
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        // Re-adding lock_cmd while unlocked acquires the delay lock.
        std::fs::write(&cfg_file.0, "[idle]\nlock_cmd = \"hyprlock\"\n")
            .map_err(|e| e.to_string())?;
        state.reload_config()?;
        assert!(state.wants_sleep_delay_lock());
        assert!(state
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        // Reloading while locked must NOT acquire a delay lock even with lock_cmd present.
        state.handle_power_event(PowerEvent::SessionLocked);
        assert!(!state
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));
        state.reload_config()?;
        assert!(!state
            .logind
            .as_mut()
            .is_some_and(LogindBridge::has_active_delay_lock));

        state.shutdown_services();
        Ok(())
    }
}
