//! What the device menu offers for each kind of call device, and which
//! entry is ticked. Kept apart from rendering so the in-call menu, the
//! command palette and the settings window agree.

use snak_chat::{CallDevices, DeviceKind};

use crate::prefs::CallDeviceChoice;

pub(crate) const SYSTEM_DEFAULT: &str = "System default";

/// One entry in a device list. `name` is `None` for the system default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceOption {
    pub(crate) label: String,
    pub(crate) name: Option<String>,
    pub(crate) checked: bool,
}

/// The system default first, then each listed device. The saved choice is
/// ticked while that device is listed; otherwise the default is, since
/// that is what a call opens in its place.
pub(crate) fn options(
    devices: &CallDevices,
    choice: &CallDeviceChoice,
    kind: DeviceKind,
) -> Vec<DeviceOption> {
    let listed = devices.of(kind);
    let chosen = choice
        .get(kind)
        .filter(|name| listed.iter().any(|d| d == name));
    let mut options = vec![DeviceOption {
        label: SYSTEM_DEFAULT.into(),
        name: None,
        checked: chosen.is_none(),
    }];
    options.extend(listed.iter().map(|device| DeviceOption {
        label: device.clone(),
        name: Some(device.clone()),
        checked: chosen == Some(device.as_str()),
    }));
    options
}

/// The kinds a call can switch: the camera only when calls carry video.
pub(crate) fn kinds(video: bool) -> Vec<DeviceKind> {
    DeviceKind::ALL
        .into_iter()
        .filter(|kind| video || *kind != DeviceKind::Camera)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> CallDevices {
        CallDevices {
            microphones: vec!["Built-in".into(), "USB".into()],
            speakers: vec!["Built-in".into()],
            cameras: Vec::new(),
        }
    }

    fn ticked(options: &[DeviceOption]) -> Vec<&str> {
        options
            .iter()
            .filter(|o| o.checked)
            .map(|o| o.label.as_str())
            .collect()
    }

    #[test]
    fn the_default_comes_first_and_is_ticked_with_no_choice() {
        let options = options(
            &devices(),
            &CallDeviceChoice::default(),
            DeviceKind::Microphone,
        );
        let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, [SYSTEM_DEFAULT, "Built-in", "USB"]);
        assert_eq!(ticked(&options), [SYSTEM_DEFAULT]);
        assert_eq!(options[0].name, None);
    }

    #[test]
    fn the_chosen_device_is_ticked() {
        let mut choice = CallDeviceChoice::default();
        choice.set(DeviceKind::Microphone, Some("USB".into()));
        let options = options(&devices(), &choice, DeviceKind::Microphone);
        assert_eq!(ticked(&options), ["USB"]);
    }

    #[test]
    fn a_chosen_device_that_is_unplugged_shows_the_default_in_use() {
        let mut choice = CallDeviceChoice::default();
        choice.set(DeviceKind::Speaker, Some("Headset".into()));
        let options = options(&devices(), &choice, DeviceKind::Speaker);
        assert_eq!(ticked(&options), [SYSTEM_DEFAULT]);
        assert!(!options.iter().any(|o| o.label == "Headset"));
    }

    #[test]
    fn the_camera_is_offered_only_with_video() {
        assert_eq!(
            kinds(true),
            [
                DeviceKind::Microphone,
                DeviceKind::Speaker,
                DeviceKind::Camera
            ]
        );
        assert_eq!(kinds(false), [DeviceKind::Microphone, DeviceKind::Speaker]);
    }
}
