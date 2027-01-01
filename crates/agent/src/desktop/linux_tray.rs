//! The tray icon on Linux desktops that support the StatusNotifierItem protocol. KDE does.

use std::time::Duration;

use ksni::menu::{RadioGroup, RadioItem, StandardItem};
use ksni::{Category, Icon, MenuItem, ToolTip, TrayMethods};
use tracing::warn;

use super::tray::{Choice, Entry, PROGRAM, Status, Tray};
use super::viewer;

struct TrayIcon {
    status: Status,
    choices: tokio::sync::mpsc::UnboundedSender<Choice>,
}

/// Shows the icon for as long as there is a status.
pub(super) async fn show(mut tray: Tray) {
    let mut failed = false;
    let handle = loop {
        let status = tray.status.borrow_and_update().clone();
        let icon = TrayIcon { status, choices: tray.choices.clone() };
        // The agent often starts before the panel. Then the icon appears once that is there.
        match icon.assume_sni_available(true).spawn().await {
            Ok(handle) => break handle,
            Err(e) => {
                // Once is enough for the log.
                if !std::mem::replace(&mut failed, true) {
                    warn!("there is no icon in the tray for now: {e}");
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        if tray.status.has_changed().is_err() {
            return;
        }
    };
    while tray.status.changed().await.is_ok() {
        let status = tray.status.borrow_and_update().clone();
        let change = |icon: &mut TrayIcon| {
            icon.status = without_gone(&icon.status, &status);
        };
        if handle.update(change).await.is_none() || handle.update(|icon| icon.status = status).await.is_none()
        {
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
        ToolTip { title: PROGRAM.into(), description: self.status.title(), ..ToolTip::default() }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu: Vec<MenuItem<Self>> = Vec::new();
        // Those that exclude each other have to be one group. As single items with a tick, KDE takes the tick
        // away when the user clicks on the one that has it.
        let mut group: Vec<(RadioItem, Option<Choice>)> = Vec::new();
        let mut selected = usize::MAX;
        let mut place = 0;
        for entry in self.status.menu() {
            // A single underscore would mark the letter after it.
            match entry.map_label(|label| label.replace('_', "__")) {
                Entry::Separator => menu.push(MenuItem::Separator),
                Entry::Text(label) => {
                    menu.push(StandardItem { label, enabled: false, ..StandardItem::default() }.into());
                }
                Entry::Action { label, chosen: None, choice } => {
                    let activate = Box::new(move |icon: &mut Self, token| icon.choose(choice, token));
                    let (enabled, accessible_desc) = (choice.is_some(), identity(&label, choice));
                    let item =
                        StandardItem { label, accessible_desc, enabled, activate, ..StandardItem::default() };
                    menu.push(item.into());
                }
                Entry::Action { label, chosen: Some(chosen), choice } => {
                    if group.is_empty() {
                        place = menu.len();
                    }
                    if chosen {
                        selected = group.len();
                    }
                    let enabled = choice.is_some();
                    group.push((RadioItem { label, enabled, ..RadioItem::default() }, choice));
                }
            }
        }
        let (options, choices): (Vec<_>, Vec<_>) = group.into_iter().unzip();
        let select = Box::new(move |icon: &mut Self, index: usize, token| {
            icon.choose(choices.get(index).copied().flatten(), token);
        });
        menu.insert(place, RadioGroup { selected, select, options }.into());
        menu
    }
}

/// What to show first. Whoever is gone goes before anything else changes, because in a menu that keeps its shape, the library
/// takes each entry for the one that was in its place. See also [`identity`].
fn without_gone(before: &Status, now: &Status) -> Status {
    let mut first = before.clone();
    first.connected.retain(|person| now.connected.contains(person));
    first
}

/// What tells entries with the same label apart. Otherwise, a click on somebody who has just left could count for somebody
/// else with the same name.
fn identity(label: &str, choice: Option<Choice>) -> String {
    match choice {
        Some(
            Choice::Disconnect(number)
            | Choice::Chat(number)
            | Choice::Call(number)
            | Choice::AskAgain(number),
        ) => format!("{label}, number {number}"),
        _ => String::new(),
    }
}

impl TrayIcon {
    fn choose(&self, choice: Option<Choice>, token: Option<String>) {
        match choice {
            // Right here, because of the token.
            Some(Choice::OpenViewer) => viewer::open(token),
            Some(choice) => _ = self.choices.send(choice),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use ksni::Tray as _;

    use super::super::tray::{Connected, person};
    use super::*;

    #[test]
    fn nobody_is_taken_for_somebody_with_the_same_name() {
        let connected = vec![person(7, "Anna"), Connected { session: 9, ..person(0, "Anna") }];
        let status = Status { online: true, connected, ..Status::default() };
        let next = vec![status.connected[1].clone(), person(10, "Ben")];
        let first = without_gone(&status, &Status { connected: next, calling: true, ..status.clone() });
        assert_eq!(first, Status { connected: status.connected[1..].to_vec(), ..status.clone() });
        let icon = TrayIcon { status, choices: tokio::sync::mpsc::unbounded_channel().0 };
        let entries = icon.menu().into_iter().filter_map(|item| match item {
            MenuItem::Standard(item) if item.label == "Disconnect Anna" => Some(item.accessible_desc),
            _ => None,
        });
        assert_eq!(entries.collect::<Vec<_>>(), ["Disconnect Anna, number 7", "Disconnect Anna, number 9"]);
    }
}
