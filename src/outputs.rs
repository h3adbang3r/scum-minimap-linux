//! Lists the Wayland outputs (monitors) for the settings window.

use anyhow::Result;
use smithay_client_toolkit::{
    delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
};
use wayland_client::{globals::registry_queue_init, protocol::wl_output, Connection, QueueHandle};

#[derive(Clone, Debug)]
pub struct Monitor {
    pub name: String,
    pub description: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
}

struct Lister {
    registry_state: RegistryState,
    output_state: OutputState,
}

pub fn list() -> Result<Vec<Monitor>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Lister>(&conn)?;
    let qh = queue.handle();
    let mut lister = Lister { registry_state: RegistryState::new(&globals), output_state: OutputState::new(&globals, &qh) };
    queue.roundtrip(&mut lister)?;
    queue.roundtrip(&mut lister)?;
    let os = &lister.output_state;
    let mut monitors: Vec<Monitor> = os
        .outputs()
        .filter_map(|o| {
            let info = os.info(&o)?;
            let (width, height) = info.logical_size.unwrap_or((0, 0));
            let (x, y) = info.logical_position.unwrap_or((0, 0));
            Some(Monitor {
                name: info.name.clone()?,
                description: info.description.clone().unwrap_or_else(|| info.model.clone()),
                width,
                height,
                x,
                y,
            })
        })
        .collect();
    monitors.sort_by_key(|m| (m.x, m.y));
    Ok(monitors)
}

impl OutputHandler for Lister {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

delegate_registry!(Lister);

impl ProvidesRegistryState for Lister {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(Lister);
