use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

use crate::application::{registry::ReceiverSnapshot, state::ServerState};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Receivers,
    Information,
    Settings,
}

#[derive(Clone)]
pub(super) enum Command {
    Show(Page),
    Toggle,
    OpenTrayMenu { x: i32, y: i32 },
    DeviceVolume(u64, u16),
    Exit,
    SelectPairing(usize),
    CopyPairing,
    CopyFingerprint,
}

struct VolumeRequest {
    request: u32,
    index: u16,
    at: Instant,
}

pub(super) struct Controller {
    pub server: ServerState,
    pub receivers: Vec<ReceiverSnapshot>,
    pub page: Page,
    pub notice: String,
    registry_version: u64,
    desired: BTreeMap<u64, u16>,
    in_flight: BTreeMap<u64, VolumeRequest>,
}

impl Controller {
    pub fn new(server: ServerState) -> Self {
        let mut controller = Self {
            server,
            receivers: Vec::new(),
            page: Page::Receivers,
            notice: String::new(),
            registry_version: 0,
            desired: BTreeMap::new(),
            in_flight: BTreeMap::new(),
        };
        controller.refresh();
        controller
    }

    pub fn refresh(&mut self) -> bool {
        let version = self.server.registry.version();
        let changed = version != self.registry_version;
        if changed {
            self.receivers = self.server.registry.snapshots();
            self.registry_version = version;
            self.desired
                .retain(|id, _| self.receivers.iter().any(|r| r.id == *id));
        }
        if self.in_flight.is_empty() {
            return changed;
        }
        let pending_count = self.in_flight.len();
        self.in_flight.retain(|id, pending| {
            if !self.receivers.iter().any(|r| r.id == *id) {
                return false;
            }
            if let Some(reply) = self.server.registry.take_reply(*id, pending.request) {
                if (reply.failed || reply.volume != pending.index) && !self.desired.contains_key(id)
                {
                    self.notice = format!("{} 无法应用音量，请检查系统限制", reply.name);
                }
                return false;
            }
            if pending.at.elapsed() >= Duration::from_secs(4) {
                if !self.desired.contains_key(id) {
                    self.notice = "音量指令未收到确认，请检查连接".into();
                }
                return false;
            }
            true
        });

        if self.in_flight.len() == pending_count {
            return changed;
        }
        let ready: Vec<(u64, u16)> = self
            .desired
            .iter()
            .filter(|(id, _)| !self.in_flight.contains_key(id))
            .map(|(id, index)| (*id, *index))
            .collect();
        for (id, index) in ready {
            self.desired.remove(&id);
            match self.server.registry.request(id, Some(index)) {
                Ok(request) => {
                    self.in_flight.insert(
                        id,
                        VolumeRequest {
                            request,
                            index,
                            at: Instant::now(),
                        },
                    );
                }
                Err(error) => {
                    self.notice = format!("{error:#}");
                }
            }
        }
        true
    }

    pub fn volume(&self, receiver: &ReceiverSnapshot) -> u16 {
        self.desired
            .get(&receiver.id)
            .copied()
            .or_else(|| self.in_flight.get(&receiver.id).map(|r| r.index))
            .or_else(|| receiver.device.as_ref().map(|d| d.volume))
            .unwrap_or(0)
    }

    pub fn command(&mut self, command: Command) {
        if let Err(error) = self.execute(command) {
            self.notice = format!("{error:#}");
        }
    }

    fn execute(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Show(page) => self.page = page,
            Command::Toggle => {
                self.server
                    .transmission
                    .set_enabled(!self.server.transmission.is_enabled());
            }
            Command::Exit => {
                self.server.shutdown.cancel();
            }
            Command::DeviceVolume(id, requested) => {
                let device = self
                    .receivers
                    .iter()
                    .find(|r| r.id == id)
                    .and_then(|r| r.device.as_ref())
                    .context("设备尚未就绪")?;
                ensure!(!device.fixed && !device.failed, "设备无法调整音量");
                let index = requested.clamp(device.minimum, device.maximum);
                self.notice.clear();
                if self.in_flight.contains_key(&id) {
                    self.desired.insert(id, index);
                } else if device.volume != index {
                    let request = self.server.registry.request(id, Some(index))?;
                    self.in_flight.insert(
                        id,
                        VolumeRequest {
                            request,
                            index,
                            at: Instant::now(),
                        },
                    );
                }
            }
            Command::OpenTrayMenu { .. }
            | Command::SelectPairing(_)
            | Command::CopyPairing
            | Command::CopyFingerprint => {}
        }
        Ok(())
    }
}
