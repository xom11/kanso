use std::collections::HashMap;

use kanso_core::{OutputId, WindowId, WindowState};
use smithay::output::Output;
use smithay::reexports::wayland_server::{
    backend::{ClientId, GlobalId, ObjectId},
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use wayland_protocols_wlr::foreign_toplevel::v1::server::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

const MANAGER_VERSION: u32 = 3;

/// Operations delegated from `zwlr_foreign_toplevel_manager_v1` into the compositor state.
pub trait WlrForeignToplevelHandler: Sized + 'static {
    fn wlr_foreign_toplevel_state(&mut self) -> &mut WlrForeignToplevelManagerState;
    fn wlr_activate_window(&mut self, id: WindowId);
    fn wlr_close_window(&mut self, id: WindowId);
    fn wlr_set_maximized(&mut self, id: WindowId, maximized: bool);
    fn wlr_set_minimized(&mut self, id: WindowId, minimized: bool);
    fn wlr_set_fullscreen(&mut self, id: WindowId, fullscreen: bool, output: Option<Output>);
}

#[derive(Debug, Clone)]
struct TrackedToplevel {
    id: WindowId,
    title: String,
    app_id: String,
    outputs: Vec<Output>,
    maximized: bool,
    minimized: bool,
    activated: bool,
    fullscreen: bool,
    handles: Vec<ZwlrForeignToplevelHandleV1>,
}

/// Global user data for `zwlr_foreign_toplevel_manager_v1`.
pub struct WlrForeignToplevelGlobalData {
    filter: Box<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>,
}

impl std::fmt::Debug for WlrForeignToplevelGlobalData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WlrForeignToplevelGlobalData")
            .finish_non_exhaustive()
    }
}

/// User data attached to each `zwlr_foreign_toplevel_manager_v1` bound instance.
#[derive(Debug, Default)]
pub struct WlrForeignToplevelManagerUserData;

/// User data attached to each `zwlr_foreign_toplevel_handle_v1` resource.
#[derive(Debug, Clone, Copy)]
pub struct WlrForeignToplevelHandleUserData {
    window_id: WindowId,
}

/// Server state for `zwlr_foreign_toplevel_manager_v1`.
#[derive(Debug)]
pub struct WlrForeignToplevelManagerState {
    global: GlobalId,
    dh: DisplayHandle,
    managers: Vec<ZwlrForeignToplevelManagerV1>,
    toplevels: HashMap<WindowId, TrackedToplevel>,
}

impl WlrForeignToplevelManagerState {
    #[allow(dead_code)]
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrForeignToplevelManagerV1, WlrForeignToplevelGlobalData>
            + Dispatch<ZwlrForeignToplevelManagerV1, WlrForeignToplevelManagerUserData>
            + Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandleUserData>
            + WlrForeignToplevelHandler,
    {
        Self::new_with_filter::<D, _>(dh, |_| true)
    }

    pub fn new_with_filter<D, F>(dh: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<ZwlrForeignToplevelManagerV1, WlrForeignToplevelGlobalData>
            + Dispatch<ZwlrForeignToplevelManagerV1, WlrForeignToplevelManagerUserData>
            + Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandleUserData>
            + WlrForeignToplevelHandler,
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, ZwlrForeignToplevelManagerV1, _>(
            MANAGER_VERSION,
            WlrForeignToplevelGlobalData {
                filter: Box::new(filter),
            },
        );
        Self {
            global,
            dh: dh.clone(),
            managers: Vec::new(),
            toplevels: HashMap::new(),
        }
    }

    #[allow(dead_code)]
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// Register a newly mapped window and advertise it to all bound managers.
    pub fn add_toplevel<D>(&mut self, win: &WindowState, output: Option<&Output>, activated: bool)
    where
        D: Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandleUserData>
            + WlrForeignToplevelHandler,
    {
        let outputs: Vec<Output> = output.cloned().into_iter().collect();
        let mut entry = TrackedToplevel {
            id: win.id,
            title: win.title.clone(),
            app_id: win.app_id.clone(),
            outputs,
            maximized: win.maximized,
            minimized: win.minimized,
            activated,
            fullscreen: win.fullscreen,
            handles: Vec::with_capacity(self.managers.len()),
        };

        for manager in &self.managers {
            if let Some(handle) = create_handle_for_manager::<D>(&self.dh, manager, &entry) {
                entry.handles.push(handle);
            }
        }

        self.toplevels.insert(win.id, entry);
    }

    /// Synchronize updated window metadata, output visibility, and state flags.
    pub fn sync_toplevel(&mut self, win: &WindowState, output: Option<&Output>, activated: bool) {
        let Some(entry) = self.toplevels.get_mut(&win.id) else {
            return;
        };

        let mut dirty = false;

        if entry.title != win.title {
            entry.title.clone_from(&win.title);
            for handle in &entry.handles {
                handle.title(entry.title.clone());
            }
            dirty = true;
        }

        if entry.app_id != win.app_id {
            entry.app_id.clone_from(&win.app_id);
            for handle in &entry.handles {
                handle.app_id(entry.app_id.clone());
            }
            dirty = true;
        }

        let desired_outputs: Vec<Output> = output.cloned().into_iter().collect();
        if entry.outputs != desired_outputs {
            for old_out in &entry.outputs {
                if !desired_outputs.contains(old_out) {
                    send_output_leave_all(&entry.handles, old_out);
                }
            }
            for new_out in &desired_outputs {
                if !entry.outputs.contains(new_out) {
                    send_output_enter_all(&entry.handles, new_out);
                }
            }
            entry.outputs = desired_outputs;
            dirty = true;
        }

        if entry.maximized != win.maximized
            || entry.minimized != win.minimized
            || entry.activated != activated
            || entry.fullscreen != win.fullscreen
        {
            entry.maximized = win.maximized;
            entry.minimized = win.minimized;
            entry.activated = activated;
            entry.fullscreen = win.fullscreen;
            let bytes = encode_state_bytes(
                entry.maximized,
                entry.minimized,
                entry.activated,
                entry.fullscreen,
            );
            for handle in &entry.handles {
                handle.state(bytes.clone());
            }
            dirty = true;
        }

        if dirty {
            for handle in &entry.handles {
                handle.done();
            }
        }
    }

    /// Notify clients that a toplevel was closed and stop tracking it.
    pub fn remove_toplevel(&mut self, id: WindowId) {
        let Some(entry) = self.toplevels.remove(&id) else {
            return;
        };
        for handle in entry.handles {
            handle.closed();
        }
    }

    /// Look up the [`OutputId`] matching a `wl_output` if any, unused helper kept internal.
    #[allow(dead_code)]
    pub fn has_toplevel(&self, id: WindowId) -> bool {
        self.toplevels.contains_key(&id)
    }

    #[allow(dead_code)]
    pub fn window_output_name(&self, id: WindowId) -> Option<OutputId> {
        self.toplevels
            .get(&id)
            .and_then(|e| e.outputs.first())
            .map(|o| OutputId::new(o.name()))
    }
}

fn create_handle_for_manager<D>(
    dh: &DisplayHandle,
    manager: &ZwlrForeignToplevelManagerV1,
    entry: &TrackedToplevel,
) -> Option<ZwlrForeignToplevelHandleV1>
where
    D: Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandleUserData> + 'static,
{
    let client = dh.get_client(manager.id()).ok()?;
    let handle = client
        .create_resource::<ZwlrForeignToplevelHandleV1, _, D>(
            dh,
            manager.version(),
            WlrForeignToplevelHandleUserData {
                window_id: entry.id,
            },
        )
        .ok()?;

    manager.toplevel(&handle);
    handle.title(entry.title.clone());
    handle.app_id(entry.app_id.clone());

    for out in &entry.outputs {
        for wl_out in out.client_outputs(&client) {
            handle.output_enter(&wl_out);
        }
    }

    let bytes = encode_state_bytes(
        entry.maximized,
        entry.minimized,
        entry.activated,
        entry.fullscreen,
    );
    handle.state(bytes);
    handle.done();
    Some(handle)
}

fn send_output_enter_all(handles: &[ZwlrForeignToplevelHandleV1], output: &Output) {
    for handle in handles {
        let Some(client) = handle.client() else {
            continue;
        };
        for wl_out in output.client_outputs(&client) {
            handle.output_enter(&wl_out);
        }
    }
}

fn send_output_leave_all(handles: &[ZwlrForeignToplevelHandleV1], output: &Output) {
    for handle in handles {
        let Some(client) = handle.client() else {
            continue;
        };
        for wl_out in output.client_outputs(&client) {
            handle.output_leave(&wl_out);
        }
    }
}

fn encode_state_bytes(
    maximized: bool,
    minimized: bool,
    activated: bool,
    fullscreen: bool,
) -> Vec<u8> {
    let mut states: Vec<u32> = Vec::with_capacity(4);
    if maximized {
        states.push(zwlr_foreign_toplevel_handle_v1::State::Maximized as u32);
    }
    if minimized {
        states.push(zwlr_foreign_toplevel_handle_v1::State::Minimized as u32);
    }
    if activated {
        states.push(zwlr_foreign_toplevel_handle_v1::State::Activated as u32);
    }
    if fullscreen {
        states.push(zwlr_foreign_toplevel_handle_v1::State::Fullscreen as u32);
    }

    let mut out = Vec::with_capacity(states.len() * 4);
    for val in states {
        out.extend_from_slice(&val.to_ne_bytes());
    }
    out
}

impl<D> GlobalDispatch2<ZwlrForeignToplevelManagerV1, D> for WlrForeignToplevelGlobalData
where
    D: Dispatch<ZwlrForeignToplevelManagerV1, WlrForeignToplevelManagerUserData>
        + Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandleUserData>
        + WlrForeignToplevelHandler,
{
    fn bind(
        &self,
        state: &mut D,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, WlrForeignToplevelManagerUserData);
        let mgr_state = state.wlr_foreign_toplevel_state();
        for entry in mgr_state.toplevels.values_mut() {
            if let Some(handle) = create_handle_for_manager::<D>(dh, &manager, entry) {
                entry.handles.push(handle);
            }
        }
        mgr_state.managers.push(manager);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<ZwlrForeignToplevelManagerV1, D> for WlrForeignToplevelManagerUserData
where
    D: WlrForeignToplevelHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        manager: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Request::Stop = request {
            let mgr_state = state.wlr_foreign_toplevel_state();
            mgr_state.managers.retain(|m| m != manager);
            manager.finished();
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, manager: &ZwlrForeignToplevelManagerV1) {
        state
            .wlr_foreign_toplevel_state()
            .managers
            .retain(|m| m != manager);
    }
}

impl<D> Dispatch2<ZwlrForeignToplevelHandleV1, D> for WlrForeignToplevelHandleUserData
where
    D: WlrForeignToplevelHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        _resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_foreign_toplevel_handle_v1::Request::Activate { .. } => {
                state.wlr_activate_window(self.window_id);
            }
            zwlr_foreign_toplevel_handle_v1::Request::Close => {
                state.wlr_close_window(self.window_id);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetMaximized => {
                state.wlr_set_maximized(self.window_id, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMaximized => {
                state.wlr_set_maximized(self.window_id, false);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetMinimized => {
                state.wlr_set_minimized(self.window_id, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMinimized => {
                state.wlr_set_minimized(self.window_id, false);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetFullscreen { output } => {
                let target_output = output.as_ref().and_then(Output::from_resource);
                state.wlr_set_fullscreen(self.window_id, true, target_output);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetFullscreen => {
                state.wlr_set_fullscreen(self.window_id, false, None);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetRectangle { .. }
            | zwlr_foreign_toplevel_handle_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, resource: &ZwlrForeignToplevelHandleV1) {
        let resource_id: ObjectId = resource.id();
        if let Some(entry) = state
            .wlr_foreign_toplevel_state()
            .toplevels
            .get_mut(&self.window_id)
        {
            entry.handles.retain(|h| h.id() != resource_id);
        }
    }
}
