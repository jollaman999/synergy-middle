//! StatusNotifierItem over D-Bus (KDE Plasma, GNOME with the AppIndicator
//! extension, XFCE, LXQt, waybar and others).

use std::sync::mpsc::Sender;

use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};

use super::{APP_NAME, MenuEntry, State, TrayAction, TrayStatus, icon};
use crate::i18n::Key;

const ICON_SIZES: [u32; 6] = [16, 22, 24, 32, 48, 64];

struct Item {
    status: TrayStatus,
    actions: Sender<TrayAction>,
}

/// dbusmenu reads a single underscore as an access key marker.
fn escape_label(s: &str) -> String {
    s.replace('_', "__")
}

/// The tooltip text below the title. Hosts read it differently: xfce4-panel
/// parses it as Pango markup, which has no `<br/>` (one makes the whole
/// tooltip fail and show empty) and breaks lines at "\n"; Plasma shows it
/// as plain text, where "\n" breaks lines too, unless it looks like rich
/// text. So lines are joined with "\n" and only '&' and '<', which Pango
/// cannot take bare, are escaped; '>' stays as it is for Plasma.
fn description(lines: &[String]) -> String {
    lines
        .iter()
        .map(|l| l.replace('&', "&amp;").replace('<', "&lt;"))
        .collect::<Vec<_>>()
        .join("\n")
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
        let dot = icon::dot(self.status.state);
        ICON_SIZES
            .iter()
            .map(|&size| ksni::Icon {
                width: size as i32,
                height: size as i32,
                data: icon::render(size, dot).argb_be(),
            })
            .collect()
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.status.tooltip(),
            description: description(&self.status.details()),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(TrayAction::OpenSettings);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let action = |label: Key, action: TrayAction| -> MenuItem<Self> {
            StandardItem {
                label: escape_label(self.status.text(label)),
                activate: Box::new(move |this: &mut Self| {
                    let _ = this.actions.send(action);
                }),
                ..Default::default()
            }
            .into()
        };
        self.status
            .menu()
            .into_iter()
            .map(|entry| match entry {
                MenuEntry::Status(line) => StandardItem {
                    label: escape_label(&line),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                MenuEntry::Separator => MenuItem::Separator,
                MenuEntry::Settings => action(Key::MenuSettings, TrayAction::OpenSettings),
                MenuEntry::Info => action(Key::MenuInfo, TrayAction::OpenInfo),
                MenuEntry::Trace { checked } => CheckmarkItem {
                    label: escape_label(self.status.text(Key::MenuTrace)),
                    checked,
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.actions.send(TrayAction::ToggleTrace);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuEntry::ReconnectClipboard => {
                    action(Key::MenuReconnectClipboard, TrayAction::ReconnectClipboard)
                }
                MenuEntry::Update(version) => StandardItem {
                    label: escape_label(&MenuEntry::update_label(self.status.lang, &version)),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.actions.send(TrayAction::InstallUpdate);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuEntry::Install => action(Key::MenuInstall, TrayAction::OpenSetup),
                MenuEntry::Uninstall => action(Key::MenuUninstall, TrayAction::OpenSetup),
                MenuEntry::Quit => action(Key::MenuQuit, TrayAction::Quit),
            })
            .collect()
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
    fn description_is_lines_pango_and_plasma_both_read() {
        let lines = [
            "Signal: fake-client[88] -> Xvfb[11] via X11, 1 socket".to_string(),
            "Clipboard: off".to_string(),
            "Error: a<b> & c".to_string(),
            "클립보드: 멈춤: 接続 剪貼簿".to_string(),
        ];
        assert_eq!(
            description(&lines),
            "Signal: fake-client[88] -> Xvfb[11] via X11, 1 socket\nClipboard: off\n\
             Error: a&lt;b> &amp; c\n클립보드: 멈춤: 接続 剪貼簿"
        );
        assert_eq!(description(&[]), "");
        assert_eq!(escape_label("min_polling_rate"), "min__polling__rate");
    }
}
