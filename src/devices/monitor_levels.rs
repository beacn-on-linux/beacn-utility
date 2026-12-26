use anyhow::{Result, bail, ensure};
use beacn_lib::audio::BeacnAudioDevice;
use beacn_lib::audio::messages::Message;
use beacn_lib::audio::messages::headphones::{HPLevel, HPMicMonitorLevel, Headphones};
use beacn_lib::manager::DeviceType;
use beacn_lib::types::HasRange;
use iced::futures::FutureExt;
use log::warn;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use tokio::time::{Duration, Instant};

const SAVE_INTERVAL: Duration = Duration::from_secs(1);
type Levels = (f32, f32);

pub(super) struct MonitorStore {
    path: PathBuf,
    levels: BTreeMap<String, Levels>,
    dirty: bool,
    next_write: Instant,
}

impl MonitorStore {
    pub(super) fn load() -> Result<Self> {
        Ok(Self::open(
            crate::get_config_path()?.join("linked-monitor-levels.json"),
        ))
    }

    fn open(path: PathBuf) -> Self {
        let levels = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                warn!("Ignoring invalid linked monitor levels: {e}");
                BTreeMap::new()
            }),
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                warn!("Could not read linked monitor levels: {e}");
                BTreeMap::new()
            }
        };
        Self {
            path,
            levels,
            dirty: false,
            next_write: Instant::now(),
        }
    }

    pub(super) async fn sync(
        &mut self,
        device: &dyn BeacnAudioDevice,
        device_type: DeviceType,
        restore: bool,
    ) {
        let serial = device.get_serial();
        if serial.trim().is_empty() || serial == "Unknown" {
            return;
        }
        let saved = if restore {
            self.levels.get(&serial).copied()
        } else {
            None
        };
        match restore_levels(device_type, saved, move |msg| async move {
            AssertUnwindSafe(device.handle_message(msg))
                .catch_unwind()
                .await
                .map_err(|_| anyhow::anyhow!("Audio device handler panicked"))?
                .map_err(Into::into)
        })
        .await
        {
            Ok(levels) => self.update(serial, levels),
            Err(e) => warn!("Could not sync linked monitor levels: {e}"),
        }
    }

    fn update(&mut self, serial: String, levels: Option<Levels>) {
        if let Some(levels) = levels {
            if self.levels.get(&serial) != Some(&levels) {
                self.levels.insert(serial, levels);
                self.dirty = true;
            }
        } else if self.levels.remove(&serial).is_some() {
            self.dirty = true;
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.dirty.then_some(self.next_write)
    }

    pub(super) fn flush(&mut self, now: Instant) {
        if !self.dirty || now < self.next_write {
            return;
        }
        let temp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        let result = (|| -> Result<()> {
            let bytes = serde_json::to_vec(&self.levels)?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            let result = file.write_all(&bytes);
            drop(file);
            if let Err(e) = result.and_then(|()| fs::rename(&temp, &self.path)) {
                let _ = fs::remove_file(&temp);
                return Err(e.into());
            }
            Ok(())
        })();
        // Count failed attempts too; rapid changes must not cause an I/O retry loop.
        self.next_write = now + SAVE_INTERVAL;
        match result {
            Ok(()) => self.dirty = false,
            Err(e) => warn!("Could not save linked monitor levels: {e}"),
        }
    }
}

pub(super) fn is_level_or_link_change(msg: Message) -> bool {
    use Headphones::*;
    matches!(
        msg,
        Message::Headphones(
            HeadphoneLevel(_)
                | MicMonitor(_)
                | StudioMicMonitor(_)
                | MicChannelsLinked(_)
                | StudioChannelsLinked(_)
        )
    )
}

fn valid_levels((headphone, monitor): Levels) -> bool {
    HPLevel::range().contains(&headphone) && HPMicMonitorLevel::range().contains(&monitor)
}

async fn restore_levels<F: Future<Output = Result<Message>>>(
    device_type: DeviceType,
    saved: Option<Levels>,
    mut send: impl FnMut(Message) -> F,
) -> Result<Option<Levels>> {
    use Headphones::*;
    let (link_query, monitor_query) = match device_type {
        DeviceType::BeacnMic => (GetMicChannelsLinked, GetMicMonitor),
        DeviceType::BeacnStudio => (GetStudioChannelsLinked, GetStudioMicMonitor),
        _ => bail!("Unsupported device type"),
    };
    let linked = match send(Message::Headphones(link_query)).await? {
        Message::Headphones(MicChannelsLinked(linked)) if device_type == DeviceType::BeacnMic => {
            linked
        }
        Message::Headphones(StudioChannelsLinked(linked))
            if device_type == DeviceType::BeacnStudio =>
        {
            linked
        }
        _ => bail!("Unexpected monitor link response"),
    };
    if !linked {
        return Ok(None);
    }

    let saved = saved.filter(|levels| valid_levels(*levels));
    if let Some((headphone, monitor)) = saved {
        send(Message::Headphones(HeadphoneLevel(HPLevel(headphone)))).await?;
        let monitor = HPMicMonitorLevel(monitor);
        let command = match device_type {
            DeviceType::BeacnStudio => StudioMicMonitor(monitor),
            _ => MicMonitor(monitor),
        };
        send(Message::Headphones(command)).await?;
    }

    let Message::Headphones(HeadphoneLevel(headphone)) =
        send(Message::Headphones(GetHeadphoneLevel)).await?
    else {
        bail!("Unexpected headphone level response");
    };
    let monitor = match (device_type, send(Message::Headphones(monitor_query)).await?) {
        (DeviceType::BeacnMic, Message::Headphones(MicMonitor(level)))
        | (DeviceType::BeacnStudio, Message::Headphones(StudioMicMonitor(level))) => level,
        _ => bail!("Unexpected mic monitor level response"),
    };
    let levels = (headphone.0, monitor.0);
    ensure!(
        valid_levels(levels),
        "Device reported invalid monitor levels"
    );
    ensure!(
        saved.is_none_or(|saved| levels == saved),
        "Device did not retain both restored monitor levels"
    );
    Ok(Some(levels))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test]
    async fn linked_device_receives_both_saved_levels() {
        use Headphones::*;
        let mut requests = Vec::new();
        let confirmed = restore_levels(DeviceType::BeacnMic, Some((-32.0, -18.0)), |msg| {
            requests.push(msg);
            let Message::Headphones(msg) = msg else {
                panic!("Unexpected {msg:?}")
            };
            ready(Ok(Message::Headphones(match msg {
                GetMicChannelsLinked => MicChannelsLinked(true),
                HeadphoneLevel(v) => HeadphoneLevel(v),
                MicMonitor(v) => MicMonitor(v),
                GetHeadphoneLevel => HeadphoneLevel(HPLevel(-32.0)),
                GetMicMonitor => MicMonitor(HPMicMonitorLevel(-18.0)),
                _ => panic!("Unexpected {msg:?}"),
            })))
        })
        .await
        .unwrap();
        assert_eq!(confirmed, Some((-32.0, -18.0)));
        assert_eq!(
            format!("{requests:?}"),
            format!(
                "{:?}",
                [
                    Message::Headphones(GetMicChannelsLinked),
                    Message::Headphones(HeadphoneLevel(HPLevel(-32.0))),
                    Message::Headphones(MicMonitor(HPMicMonitorLevel(-18.0))),
                    Message::Headphones(GetHeadphoneLevel),
                    Message::Headphones(GetMicMonitor),
                ]
            )
        );
    }

    #[tokio::test]
    async fn an_unlinked_studio_never_receives_saved_levels() {
        let mut queries = 0;
        let levels = restore_levels(DeviceType::BeacnStudio, Some((-32.0, -18.0)), |msg| {
            queries += 1;
            assert!(matches!(
                msg,
                Message::Headphones(Headphones::GetStudioChannelsLinked)
            ));
            ready(Ok(Message::Headphones(Headphones::StudioChannelsLinked(
                false,
            ))))
        })
        .await
        .unwrap();
        assert_eq!(levels, None);
        assert_eq!(queries, 1);
    }

    #[tokio::test]
    async fn an_invalid_saved_pair_does_not_override_linked_device_levels() {
        use Headphones::*;
        let levels = restore_levels(
            DeviceType::BeacnStudio,
            Some((2.0, -18.0)),
            |msg| async move {
                Ok(Message::Headphones(match msg {
                    Message::Headphones(GetStudioChannelsLinked) => StudioChannelsLinked(true),
                    Message::Headphones(GetHeadphoneLevel) => HeadphoneLevel(HPLevel(-22.0)),
                    Message::Headphones(GetStudioMicMonitor) => {
                        StudioMicMonitor(HPMicMonitorLevel(-12.0))
                    }
                    _ => panic!("Unexpected {msg:?}"),
                }))
            },
        )
        .await
        .unwrap();
        assert_eq!(levels, Some((-22.0, -12.0)));
    }

    #[tokio::test]
    async fn a_failed_link_read_never_sends_saved_levels() {
        let result = restore_levels(
            DeviceType::BeacnMic,
            Some((-32.0, -18.0)),
            |msg| async move {
                assert!(matches!(
                    msg,
                    Message::Headphones(Headphones::GetMicChannelsLinked)
                ));
                bail!("disconnected");
            },
        )
        .await;
        assert_eq!(result.unwrap_err().to_string(), "disconnected");
    }

    #[test]
    fn persists_per_serial_and_flushes_only_the_latest_pair_at_the_deadline() {
        let dir = std::env::temp_dir().join(format!("beacn-monitor-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let path = dir.join("monitor.json");
        let mut store = MonitorStore::open(path.clone());
        let now = store.next_write;
        assert_eq!(store.deadline(), None);
        store.update("serial-A".into(), Some((-40.0, -60.0)));
        store.flush(now);
        assert_eq!(store.deadline(), None);
        store.update("serial-B".into(), Some((-50.0, -70.0)));
        store.update("serial-A".into(), Some((-37.0, -62.0)));
        store.update("serial-A".into(), Some((-35.0, -65.0)));
        assert_eq!(store.deadline(), Some(now + Duration::from_secs(1)));
        store.flush(now + Duration::from_millis(999));
        let disk = MonitorStore::open(path.clone());
        assert_eq!(disk.levels.get("serial-A"), Some(&(-40.0, -60.0)));
        assert!(!disk.levels.contains_key("serial-B"));
        store.flush(now + Duration::from_secs(1));
        let disk = MonitorStore::open(path.clone());
        assert_eq!(disk.levels.get("serial-A"), Some(&(-35.0, -65.0)));
        assert_eq!(disk.levels.get("serial-B"), Some(&(-50.0, -70.0)));
        store.update("serial-A".into(), None);
        store.flush(now + Duration::from_secs(2));
        let disk = MonitorStore::open(path);
        assert!(!disk.levels.contains_key("serial-A"));
        assert_eq!(disk.levels.get("serial-B"), Some(&(-50.0, -70.0)));
    }
}
