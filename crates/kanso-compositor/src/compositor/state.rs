use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kanso_config::{load_and_validate, AutostartCommand, ValidatedConfig};
use kanso_core::{
    ConnectorSnapshot, DecorationMode, LogicalRect, OutputId, OutputMode, OutputPolicyEngine,
    PowerEvent, StackingManager, WindowId, WindowState, WorkspaceId,
};
use kanso_ipc::{
    Event, OutputInfo, Request, Response, WindowInfo, WorkspaceInfo, PROTOCOL_VERSION,
};
use smithay::backend::input::TabletToolDescriptor;
use smithay::backend::renderer::utils::{on_commit_buffer_handler, RendererSurfaceStateUserData};
use smithay::delegate_dispatch2;
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output, LayerSurface,
    PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy, Space,
    Window,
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
use smithay::utils::{Clock, IsAlive, Logical, Monotonic, Point, Rectangle, Serial, Size};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    get_parent, with_states, with_surface_tree_upward, CompositorClientState, CompositorHandler,
    CompositorState, SurfaceAttributes, TraversalAction,
};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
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
    InputMethodHandler, InputMethodManagerState, PopupSurface as ImPopupSurface,
};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{
    with_pointer_constraint, ConstraintRemove, PointerConstraint, PointerConstraintsHandler,
    PointerConstraintsState,
};
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
    set_data_device_focus, DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
};
use smithay::wayland::selection::ext_data_control::{
    DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
};
use smithay::wayland::selection::primary_selection::{
    set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::selection::wlr_data_control::{
    DataControlHandler as WlrDataControlHandler, DataControlState as WlrDataControlState,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::session_lock::{
    LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
};
use smithay::wayland::shell::wlr_layer::{
    Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
    WlrLayerShellState,
};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    Configure, PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::text_input::{TextInputActivation, TextInputManagerState};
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
use super::power::PowerManager;
use super::screencopy::{ScreencopyHandler, ScreencopyManagerState};
use super::session::SessionGuard;
use super::util::{
    convert_decoration_mode, convert_mru_scope, convert_output_mode, convert_scale_rules,
    convert_window_rules, lock_or_recover, output_mode_name, parse_edge_str, parse_output_mode_str,
    spawn_command, spawn_shell, SpawnEnv,
};
use super::watcher::ConfigWatcher;
use super::xwayland::XwaylandSupervisor;

/// Per-client Wayland state attached to each connected client.
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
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
    pub relative_pointer_state: RelativePointerManagerState,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub text_input_state: TextInputManagerState,
    pub input_method_state: InputMethodManagerState,
    pub virtual_keyboard_state: VirtualKeyboardManagerState,
    pub foreign_toplevel_list_state: ForeignToplevelListState,
    pub wlr_foreign_toplevel_state: WlrForeignToplevelManagerState,
    pub screencopy_state: ScreencopyManagerState,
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
        let wlr_data_control_state =
            WlrDataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), |_| true);
        let ext_data_control_state =
            ExtDataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), |_| true);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let fractional_scale_manager_state = FractionalScaleManagerState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let cursor_shape_manager_state = CursorShapeManagerState::new::<Self>(&dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let session_lock_state = SessionLockManagerState::new::<Self, _>(&dh, |_| true);
        let idle_notifier_state = IdleNotifierState::new(&dh, loop_handle.clone());
        let idle_inhibit_state = IdleInhibitManagerState::new::<Self>(&dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&dh);
        let relative_pointer_state = RelativePointerManagerState::new::<Self>(&dh);
        let keyboard_shortcuts_inhibit_state = KeyboardShortcutsInhibitState::new::<Self>(&dh);
        let text_input_state = TextInputManagerState::new::<Self>(&dh);
        let input_method_state = InputMethodManagerState::new::<Self, _>(&dh, |_| true);
        let virtual_keyboard_state = VirtualKeyboardManagerState::new::<Self, _>(&dh, |_| true);
        let foreign_toplevel_list_state = ForeignToplevelListState::new::<Self>(&dh);
        let wlr_foreign_toplevel_state = WlrForeignToplevelManagerState::new::<Self>(&dh);
        let screencopy_state = ScreencopyManagerState::new::<Self>(&dh);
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

        let output_mode = convert_output_mode(config.config.outputs.mode);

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
            XwaylandSupervisor::start(&config.config.xwayland, &socket_name)
        } else {
            None
        };
        let session_guard = if start_session_guard {
            let sock_str = ipc.socket_path().to_string_lossy().to_string();
            Some(SessionGuard::start(
                &socket_name,
                &sock_str,
                xwayland.as_ref().and_then(XwaylandSupervisor::display_name),
                &config.config.env,
            ))
        } else {
            None
        };

        let mut power = PowerManager::new();
        power.arm_timers(&loop_handle, &config.config.idle);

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
            lid_closed: false,
            power,
            ipc,
            watcher,
            reload_debounce_token: None,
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
            relative_pointer_state,
            keyboard_shortcuts_inhibit_state,
            text_input_state,
            input_method_state,
            virtual_keyboard_state,
            foreign_toplevel_list_state,
            wlr_foreign_toplevel_state,
            screencopy_state,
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
            extra: self.config.config.env.clone(),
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
        if let Some(ref mut xw) = self.xwayland {
            xw.shutdown();
        }
        if let Some(ref mut guard) = self.session_guard {
            guard.shutdown();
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

        let rules = convert_window_rules(&new_cfg.config.window_rule);
        if let Err(err) = self.wm.set_rules(rules) {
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
        self.output_mode = convert_output_mode(new_cfg.config.outputs.mode);
        self.config = new_cfg;
        self.keybind_tracker.reset();

        if let Some(ref mut watcher) = self.watcher {
            watcher.sync_watches(&watched);
        }

        self.recompute_output_layout();
        let idle_cfg = self.config.config.idle.clone();
        let loop_handle = self.handle.clone();
        self.power.arm_timers(&loop_handle, &idle_cfg);
        self.sync_wm_to_wayland();

        info!(path = %path.display(), "reloaded Kanso configuration");
        self.ipc.broadcast_event(&Event::ConfigReloaded {
            ok: true,
            error: None,
        });
        Ok(())
    }

    pub fn set_output_mode(&mut self, mode: OutputMode) {
        self.output_mode = mode;
        self.recompute_output_layout();
    }

    /// Recompute multi-output layout and scales via [`OutputPolicyEngine`] before advertising
    /// or updating `wl_output`.
    pub fn recompute_output_layout(&mut self) {
        if self.outputs.is_empty() {
            return;
        }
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

        // Arrange layer surfaces on enabled outputs.
        for mo in &self.outputs {
            if mo.enabled {
                let mut map = layer_map_for_output(&mo.output);
                map.arrange();
            }
        }
        self.fail_inactive_screencopy_frames();
        self.broadcast_outputs_changed();
        self.sync_wm_to_wayland();
    }

    pub fn fail_inactive_screencopy_frames(&mut self) {
        let inactive: Vec<Output> = self
            .outputs
            .iter()
            .filter(|mo| !mo.enabled || !mo.dpms_on)
            .map(|mo| mo.output.clone())
            .collect();
        for output in inactive {
            self.screencopy_state.fail_output_frames(&output);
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
            let Some(managed) = self.windows.get(id) else {
                continue;
            };

            let visible = !wm_state.minimized && wm_state.workspace == active_ws;
            let activated = focused_id == Some(*id);

            managed.window.set_activated(activated);
            managed.toplevel.with_pending_state(|s| {
                if activated {
                    s.states.set(xdg_toplevel::State::Activated);
                } else {
                    s.states.unset(xdg_toplevel::State::Activated);
                }
                if wm_state.maximized {
                    s.states.set(xdg_toplevel::State::Maximized);
                } else {
                    s.states.unset(xdg_toplevel::State::Maximized);
                }
                if wm_state.fullscreen {
                    s.states.set(xdg_toplevel::State::Fullscreen);
                } else {
                    s.states.unset(xdg_toplevel::State::Fullscreen);
                }

                let target_w = (wm_state.rect.width.round() as i32).max(1);
                let target_h = (wm_state.rect.height.round() as i32).max(1);
                if wm_state.maximized || wm_state.fullscreen {
                    s.size = Some((target_w, target_h).into());
                }
            });
            managed.toplevel.send_pending_configure();

            if visible {
                let loc: Point<i32, Logical> = (
                    wm_state.rect.x.round() as i32,
                    wm_state.rect.y.round() as i32,
                )
                    .into();
                self.space
                    .map_element(managed.window.clone(), loc, activated);
            } else {
                self.space.unmap_elem(&managed.window);
            }

            let out = self.output_by_name(wm_state.output.as_str());
            self.wlr_foreign_toplevel_state
                .sync_toplevel(&wm_state, out.as_ref(), activated);
        }

        // Raise elements in Space according to `StackingManager::render_order()` bottom-to-top.
        for id in self.wm.render_order() {
            if let Some(managed) = self.windows.get(&id) {
                self.space
                    .raise_element(&managed.window, focused_id == Some(id));
            }
        }

        // Synchronize keyboard focus (lock surface > exclusive layer > focused window).
        let serial = Serial::from(0);
        let desired_focus = if self.power.is_locked() {
            self.outputs
                .iter()
                .find_map(|o| o.lock_surface.as_ref())
                .map(|ls| FocusTarget(ls.wl_surface().clone()))
        } else if let Some(layer) = self.exclusive_keyboard_layer() {
            Some(FocusTarget(layer.wl_surface().clone()))
        } else {
            focused_id
                .and_then(|id| self.windows.get(&id))
                .map(|m| FocusTarget(m.toplevel.wl_surface().clone()))
        };

        if let Some(keyboard) = self.seat.get_keyboard() {
            if keyboard.current_focus() != desired_focus {
                keyboard.set_focus(self, desired_focus, serial);
            }
        }

        if self.last_focused_window != focused_id {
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
        self.backend.request_redraw();
    }

    /// Handle a single decoded IPC [`Request`].
    pub fn handle_ipc_request(&mut self, client_id: u64, req: Request) -> Response {
        match req {
            Request::GetVersion => Response::Version {
                protocol_version: PROTOCOL_VERSION,
                kanso_version: env!("KANSO_VERSION_STRING").to_string(),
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
            Request::FocusWindow { id } => match self.wm.focus_window(WindowId(id)) {
                Ok(()) => {
                    self.sync_wm_to_wayland();
                    Response::Ok
                }
                Err(err) => Response::Error {
                    message: err.to_string(),
                },
            },
            Request::CloseWindow { id } => {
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
            Request::MruPingPong => {
                if self.wm.mru_ping_pong().is_some() {
                    self.sync_wm_to_wayland();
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
                let event = if enabled {
                    PowerEvent::UserActivity
                } else {
                    PowerEvent::IdleBlankTimeout
                };
                self.handle_power_event(event);
                // Ensure backend DPMS state directly matches explicit IPC request even if inhibited.
                self.backend.set_dpms(&mut self.outputs, enabled);
                if enabled {
                    self.backend.request_redraw();
                } else {
                    self.fail_inactive_screencopy_frames();
                }
                self.broadcast_outputs_changed();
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

    fn map_new_toplevel(&mut self, toplevel: ToplevelSurface) {
        let surface_id = toplevel.wl_surface().id();
        if self.surface_to_window.contains_key(&surface_id) {
            return;
        }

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

        let buf_size = surface_buffer_size(toplevel.wl_surface()).unwrap_or((800.0, 600.0));
        let init_w = buf_size.0.clamp(200.0, workarea.width.max(200.0));
        let init_h = buf_size.1.clamp(150.0, workarea.height.max(150.0));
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

        let window = Window::new_wayland_window(toplevel.clone());
        let ext_handle = self
            .foreign_toplevel_list_state
            .new_toplevel::<Self>(&title, &app_id);

        if let Some(wm_state) = self.wm.window(id).cloned() {
            self.wlr_foreign_toplevel_state.add_toplevel::<Self>(
                &wm_state,
                output.as_ref(),
                self.wm.focused_window() == Some(id),
            );
            let info = self.window_info(&wm_state);
            self.ipc
                .broadcast_event(&Event::WindowOpened { window: info });
        }

        self.surface_to_window.insert(surface_id, id);
        self.windows.insert(
            id,
            ManagedWindow {
                id,
                window,
                toplevel,
                ext_foreign_handle: Some(ext_handle),
                is_xwayland: false,
            },
        );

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

        self.ipc
            .broadcast_event(&Event::WindowClosed { id: win_id.0 });

        if keep_pending {
            self.pending_toplevels.insert(
                surface_id.clone(),
                PendingToplevel {
                    toplevel: managed.toplevel,
                    requested_decoration: None,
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
        let Some(win_id) = self.surface_to_window.get(&root.id()) else {
            return;
        };
        let Some(managed) = self.windows.get(win_id) else {
            return;
        };
        let Some(win_loc) = self.space.element_location(&managed.window) else {
            return;
        };
        let out = self
            .output_for_window(*win_id)
            .and_then(|o| self.space.output_geometry(&o));
        let Some(mut target) = out else {
            return;
        };
        let win_geo = managed.window.geometry();
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= win_loc + win_geo.loc;

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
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
                let buffer_offset = with_states(surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take()
                });
                if let Some(delta) = buffer_offset {
                    if let Some(wm_state) = self.wm.window(win_id) {
                        let mut rect = wm_state.rect;
                        rect.x += delta.x as f64;
                        rect.y += delta.y as f64;
                        let _ = self.wm.move_window(win_id, rect);
                        self.sync_wm_to_wayland();
                    }
                }
                if !surface_has_buffer(surface) {
                    self.unmap_toplevel_surface(&root_id, true);
                }
            }
        } else if let Some(pending) = self.pending_toplevels.get(&root_id) {
            let toplevel = pending.toplevel.clone();
            let requested_dec = pending.requested_decoration;
            if !toplevel.is_initial_configure_sent() {
                let (app_id, title) = read_toplevel_metadata(toplevel.wl_surface());
                let dec_mode = requested_dec.unwrap_or_else(|| {
                    self.effective_decoration_mode(
                        (!app_id.is_empty()).then_some(app_id.as_str()),
                        (!title.is_empty()).then_some(title.as_str()),
                    )
                });
                toplevel.with_pending_state(|s| {
                    s.decoration_mode = Some(dec_mode);
                    s.states.set(xdg_toplevel::State::Activated);
                });
                toplevel.send_configure();
            } else if &root == surface && surface_has_buffer(surface) {
                self.pending_toplevels.remove(&root_id);
                self.map_new_toplevel(toplevel);
            }
        }

        self.popups.commit(surface);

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

        // Send initial configure on popups and layer surfaces, and arrange layer maps.
        let mut layer_changed_output: Option<Output> = None;
        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let map = layer_map_for_output(&mo.output);
            if let Some(layer) =
                map.layer_for_surface(surface, smithay::desktop::WindowSurfaceType::TOPLEVEL)
            {
                let initial_sent = with_states(layer.wl_surface(), |states| {
                    states
                        .data_map
                        .get::<LayerSurfaceData>()
                        .map(|d| lock_or_recover(d).initial_configure_sent)
                        .unwrap_or(true)
                });
                if !initial_sent {
                    layer.layer_surface().send_configure();
                }
                layer_changed_output = Some(mo.output.clone());
                break;
            }
        }
        if let Some(output) = layer_changed_output {
            let mut map = layer_map_for_output(&output);
            map.arrange();
        }

        with_surface_tree_upward(
            surface,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |s, _, _| {
                if let Some(PopupKind::Xdg(ref popup)) = self.popups.find_popup(s) {
                    if !popup.is_initial_configure_sent() {
                        let _ = popup.send_configure();
                    }
                }
            },
            |_, _, _| true,
        );

        self.backend.request_redraw();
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
        let focus = target.and_then(|t| dh.get_client(t.0.id()).ok());
        set_data_device_focus(dh, seat, focus.clone());
        set_primary_focus(dh, seat, focus);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_status = image;
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, led_state: LedState) {
        self.backend.update_led_state(led_state);
    }
}

impl<B: BackendOps + 'static> TabletSeatHandler for KansoState<B> {
    type ToolFocus = FocusTarget;

    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.cursor_status = image;
    }
}

impl<B: BackendOps + 'static> SelectionHandler for KansoState<B> {
    type SelectionUserData = ();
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
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let Ok(mut grab) = self
            .popups
            .grab_popup(FocusTarget(root), kind, &seat, serial)
        else {
            return;
        };
        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial)
                    || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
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
        if let Some(win_id) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        {
            if self.wm.window(win_id).is_some_and(|w| !w.maximized) {
                self.toggle_maximize_window(win_id);
            } else {
                surface.send_configure();
            }
        } else {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(win_id) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        {
            if self.wm.window(win_id).is_some_and(|w| w.maximized) {
                self.toggle_maximize_window(win_id);
            } else {
                surface.send_configure();
            }
        } else {
            surface.send_configure();
        }
    }

    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        wl_output: Option<wl_output::WlOutput>,
    ) {
        if let Some(win_id) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        {
            let target_out = wl_output.as_ref().and_then(Output::from_resource);
            if self.wm.window(win_id).is_some_and(|w| !w.fullscreen) {
                self.toggle_fullscreen_window(win_id, target_out);
            } else {
                surface.send_configure();
            }
        } else {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if let Some(win_id) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        {
            if self.wm.window(win_id).is_some_and(|w| w.fullscreen) {
                self.toggle_fullscreen_window(win_id, None);
            } else {
                surface.send_configure();
            }
        } else {
            surface.send_configure();
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(win_id) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        {
            self.set_window_minimized(win_id, true);
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        self.pending_toplevels.remove(&key);
        self.unmap_toplevel_surface(&key, false);
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        let Some(win_id) = self.surface_to_window.get(&key).copied() else {
            return;
        };
        let (app_id, _) = read_toplevel_metadata(surface.wl_surface());
        if let Some(managed) = self.windows.get(&win_id) {
            if let Some(ref ext) = managed.ext_foreign_handle {
                ext.send_app_id(&app_id);
                ext.send_done();
            }
        }
        if let Some(w) = self.wm.window(win_id).cloned() {
            let mut updated = w;
            updated.app_id = app_id;
            let out = self.output_by_name(updated.output.as_str());
            self.wlr_foreign_toplevel_state.sync_toplevel(
                &updated,
                out.as_ref(),
                self.wm.focused_window() == Some(win_id),
            );
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        let key = surface.wl_surface().id();
        let Some(win_id) = self.surface_to_window.get(&key).copied() else {
            return;
        };
        let (_, title) = read_toplevel_metadata(surface.wl_surface());
        let _ = self.wm.update_window_title(win_id, title.clone());
        if let Some(managed) = self.windows.get(&win_id) {
            if let Some(ref ext) = managed.ext_foreign_handle {
                ext.send_title(&title);
                ext.send_done();
            }
        }
        self.sync_wm_to_wayland();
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

        let mut map = layer_map_for_output(&output);
        if let Err(err) = map.map_layer(&LayerSurface::new(surface, namespace)) {
            warn!(error = ?err, "failed mapping layer surface");
            return;
        }
        map.arrange();
        drop(map);
        self.backend.request_redraw();
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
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

impl<B: BackendOps + 'static> FractionalScaleHandler for KansoState<B> {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        let scale = self
            .surface_to_window
            .get(&root.id())
            .and_then(|id| self.output_for_window(*id))
            .or_else(|| self.primary_enabled_output())
            .map(|o| o.current_scale().fractional_scale())
            .unwrap_or(1.0);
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
        let Some((serial, seat_res)) = data.serial else {
            return false;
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
        if token_data.timestamp.elapsed().as_secs() < 10 {
            if let Some(win_id) = self.surface_to_window.get(&surface.id()).copied() {
                if self.wm.focus_window(win_id).is_ok() {
                    self.sync_wm_to_wayland();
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
        if self.power.is_locked() {
            debug!("rejecting competing session lock request while already locked");
            drop(confirmation);
            return;
        }
        confirmation.lock();
        self.handle_power_event(PowerEvent::SessionLocked);
        self.sync_wm_to_wayland();
    }

    fn unlock(&mut self) {
        for mo in &mut self.outputs {
            mo.lock_surface = None;
        }
        self.pending_session_locker = None;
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
            let origin = self
                .surface_to_window
                .get(&hint_surface.id())
                .and_then(|id| self.wm.window(*id))
                .map(|w| Point::from((w.rect.x, w.rect.y)))
                .unwrap_or_default();
            pointer.set_location(origin + hint_location);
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
        inhibitor.activate();
    }
}

impl<B: BackendOps + 'static> TextInputActivation for KansoState<B> {}

impl<B: BackendOps + 'static> InputMethodHandler for KansoState<B> {
    fn new_popup(&mut self, surface: ImPopupSurface) {
        if let Err(err) = self.popups.track_popup(PopupKind::from(surface)) {
            warn!(error = %err, "failed tracking input method popup");
        }
    }

    fn dismiss_popup(&mut self, surface: ImPopupSurface) {
        if let Some(parent_surface) = surface.get_parent().map(|p| p.surface.clone()) {
            let _ = PopupManager::dismiss_popup(&parent_surface, &PopupKind::from(surface));
        }
    }

    fn popup_repositioned(&mut self, _surface: ImPopupSurface) {}

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.surface_to_window
            .get(&parent.id())
            .and_then(|id| self.wm.window(*id))
            .map(|w| {
                Rectangle::new(
                    (w.rect.x.round() as i32, w.rect.y.round() as i32).into(),
                    (
                        w.rect.width.round().max(1.0) as i32,
                        w.rect.height.round().max(1.0) as i32,
                    )
                        .into(),
                )
            })
            .unwrap_or_default()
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
        if self.wm.focus_window(id).is_ok() {
            self.sync_wm_to_wayland();
        }
    }

    fn wlr_close_window(&mut self, id: WindowId) {
        self.close_window(id);
    }

    fn wlr_set_maximized(&mut self, id: WindowId, maximized: bool) {
        let current = self.wm.window(id).map(|w| w.maximized);
        if current == Some(!maximized) {
            self.toggle_maximize_window(id);
        }
    }

    fn wlr_set_minimized(&mut self, id: WindowId, minimized: bool) {
        self.set_window_minimized(id, minimized);
    }

    fn wlr_set_fullscreen(&mut self, id: WindowId, fullscreen: bool, output: Option<Output>) {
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
        self.outputs.iter().any(|mo| {
            &mo.output == output && mo.enabled && mo.dpms_on && mo.output.current_mode().is_some()
        })
    }

    fn screencopy_frame_queued(&mut self, _output: &Output) {
        self.backend.request_redraw();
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

delegate_dispatch2!(@<B: BackendOps + 'static> KansoState<B>);
