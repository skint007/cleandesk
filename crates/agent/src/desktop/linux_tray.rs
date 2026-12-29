//! The tray icon on Linux desktops that support the StatusNotifierItem protocol. KDE does.

use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{Category, Icon, MenuItem, ToolTip, TrayMethods};
use tracing::warn;

use super::tray::{Choice, Entry, Status, Tray};

struct TrayIcon {
    status: Status,
    choices: tokio::sync::mpsc::UnboundedSender<Choice>,
}

/// Shows the icon for as long as there is a status.
pub(super) async fn show(mut tray: Tray) {
    let status = tray.status.borrow_and_update().clone();
    let icon = TrayIcon { status, choices: tray.choices };
    // The agent often starts before the panel. Then the icon appears once that is there.
    let handle = match icon.assume_sni_available(true).spawn().await {
        Ok(handle) => handle,
        Err(e) => return warn!("there is no icon in the tray: {e}"),
    };
    while tray.status.changed().await.is_ok() {
        let status = tray.status.borrow_and_update().clone();
        if handle.update(|icon| icon.status = status).await.is_none() {
            return;
        }
    }
    handle.shutdown().await;
}

impl ksni::Tray for TrayIcon {
    // A click opens the menu too.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "dev.skint007.cleandesk".into()
    }

    fn title(&self) -> String {
        "CleanDesk".into()
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let sizes = [22, 32, 48, 64];
        let icon = |size| {
            let pixmap = self.status.icon(size)?;
            // Alpha, red, green and blue, without the colors multiplied by alpha.
            let color = pixmap.pixels().iter().map(|pixel| pixel.demultiply());
            let data = color.flat_map(|c| [c.alpha(), c.red(), c.green(), c.blue()]).collect();
            Some(Icon { width: size as i32, height: size as i32, data })
        };
        sizes.into_iter().filter_map(icon).collect()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip { title: "CleanDesk".into(), description: self.status.title(), ..ToolTip::default() }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let entry = |entry| match entry {
            Entry::Separator => MenuItem::Separator,
            Entry::Text(label) => StandardItem { label, enabled: false, ..StandardItem::default() }.into(),
            Entry::Action { label, chosen, choice } => {
                let enabled = choice.is_some();
                let choose = move |icon: &mut Self, _token| {
                    if let Some(choice) = choice {
                        let _ = icon.choices.send(choice);
                    }
                };
                match chosen {
                    None => {
                        StandardItem { label, enabled, activate: Box::new(choose), ..StandardItem::default() }
                            .into()
                    }
                    Some(checked) => CheckmarkItem {
                        label,
                        enabled,
                        checked,
                        activate: Box::new(choose),
                        ..CheckmarkItem::default()
                    }
                    .into(),
                }
            }
        };
        self.status.menu().into_iter().map(entry).collect()
    }
}
