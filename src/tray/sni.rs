//! StatusNotifierItem over D-Bus (KDE Plasma, GNOME with the AppIndicator
//! extension, XFCE, LXQt, waybar and others).

use std::sync::mpsc::Sender;

use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};

use super::{
    APP_NAME, QUIT_LABEL, RECONNECT_CLIPBOARD_LABEL, SETTINGS_LABEL, State, TRACE_LABEL,
    TrayAction, TrayStatus, icon,
};

const ICON_SIZES: [u32; 3] = [22, 32, 48];

struct Item {
    status: TrayStatus,
    actions: Sender<TrayAction>,
}

/// dbusmenu reads a single underscore as an access key marker.
fn escape_label(s: &str) -> String {
    s.replace('_', "__")
}

fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        APP_NAME.into()
    }

    fn title(&self) -> String {
        APP_NAME.into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn status(&self) -> ksni::Status {
        match self.status.state {
            State::UpstreamUnreachable | State::ConfigError => ksni::Status::NeedsAttention,
            State::WaitingForClient | State::Connected => ksni::Status::Active,
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let color = self.status.state.color();
        ICON_SIZES
            .iter()
            .map(|&size| ksni::Icon {
                width: size as i32,
                height: size as i32,
                data: icon::render(size, color).argb_be(),
            })
            .collect()
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.status.tooltip(),
            description: self
                .status
                .details()
                .iter()
                .map(|l| escape_markup(l))
                .collect::<Vec<_>>()
                .join("<br/>"),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(TrayAction::OpenSettings);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: escape_label(&self.status.summary()),
                enabled: false,
                ..Default::default()
            }
            .into(),
        ];
        if let Some(clip) = &self.status.clipboard {
            items.push(
                StandardItem {
                    label: escape_label(&clip.line()),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        if let Some(trace) = &self.status.trace {
            items.push(
                StandardItem {
                    label: escape_label(&format!("Trace: {trace}")),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        if let Some(error) = &self.status.last_error {
            items.push(
                StandardItem {
                    label: escape_label(&format!("Error: {error}")),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);
        if self
            .status
            .clipboard
            .as_ref()
            .is_some_and(|c| c.can_reconnect())
        {
            items.push(
                StandardItem {
                    label: RECONNECT_CLIPBOARD_LABEL.into(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.actions.send(TrayAction::ReconnectClipboard);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(
            StandardItem {
                label: SETTINGS_LABEL.into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.send(TrayAction::OpenSettings);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            CheckmarkItem {
                label: TRACE_LABEL.into(),
                checked: self.status.trace.is_some(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.send(TrayAction::ToggleTrace);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: QUIT_LABEL.into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.send(TrayAction::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

pub struct Handle(ksni::blocking::Handle<Item>);

impl Handle {
    pub fn update(&self, status: TrayStatus) {
        self.0.update(|item| item.status = status);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.shutdown().wait();
    }
}

/// Registers with the StatusNotifierWatcher on the session bus. Fails when
/// there is no session bus, no watcher, or no host showing items.
pub fn spawn(status: TrayStatus, actions: Sender<TrayAction>) -> Result<Handle, String> {
    Item { status, actions }
        .spawn()
        .map(Handle)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_escaped() {
        assert_eq!(escape_markup("a<b> & c"), "a&lt;b&gt; &amp; c");
        assert_eq!(escape_label("min_polling_rate"), "min__polling__rate");
    }
}
