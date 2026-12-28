//! The command palette (⌘⇧P), Zed-style: one fuzzy list of commands,
//! conversations, call devices and themes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, IndexPath, WindowExt as _,
    command::{Command, CommandGroup, CommandItem},
    h_flex,
};
use gpui_kit::*;
use snak_chat::{ConversationId, DeviceKind};

use crate::app::Snak;
use crate::call_devices::DeviceOption;
use crate::settings::{Appearance, Settings};
use crate::theme::InstalledThemes;
use crate::*;

#[derive(Clone)]
enum Entry {
    Action(Rc<dyn Fn() -> Box<dyn Action>>),
    Conversation(ConversationId),
    Theme {
        name: String,
        dark: bool,
    },
    Device {
        kind: DeviceKind,
        name: Option<String>,
    },
}

const DEVICES_GROUP: &str = "Call devices";

/// What an open palette lists, shared with its dialog so the device group
/// can be swapped in when a fresh device list arrives.
pub(crate) struct PaletteLists {
    sections: Vec<(String, Vec<CommandItem>)>,
    entries: Vec<Vec<Entry>>,
}

#[cfg(all(test, feature = "calls"))]
impl PaletteLists {
    /// The device names the palette's device rows pick.
    pub(crate) fn device_names(&self) -> Vec<String> {
        self.entries
            .iter()
            .flatten()
            .filter_map(|entry| match entry {
                Entry::Device { name, .. } => name.clone(),
                _ => None,
            })
            .collect()
    }
}

/// One palette row per device, such as "Microphone: Studio USB", with the
/// one in use marked.
fn device_items(kind: DeviceKind, options: Vec<DeviceOption>) -> Vec<(CommandItem, Entry)> {
    options
        .into_iter()
        .map(|option| {
            let label = if option.checked {
                format!("{}: {}  (in use)", kind.label(), option.label)
            } else {
                format!("{}: {}", kind.label(), option.label)
            };
            let keywords = [
                "device".to_string(),
                "call".to_string(),
                kind.label().to_string(),
                option.label.clone(),
            ];
            (
                CommandItem::new().label(label).keywords(keywords),
                Entry::Device {
                    kind,
                    name: option.name,
                },
            )
        })
        .collect()
}

fn command(label: &str, keywords: &[&str], action: impl Action + Clone) -> (CommandItem, Entry) {
    let item = CommandItem::new()
        .label(label.to_string())
        .keywords(keywords.iter().map(|k| k.to_string()))
        .action(action.boxed_clone());
    (item, Entry::Action(Rc::new(move || action.boxed_clone())))
}

fn commands(sound_test: bool) -> Vec<(CommandItem, Entry)> {
    let mut commands = vec![
        command("Jump to conversation", &["go", "switch", "search"], JumpTo),
        command(
            "New message…",
            &["dm", "direct", "chat", "person", "start", "write"],
            NewDirectMessage,
        ),
        command("Show all unreads", &["inbox"], ShowUnreads),
        command("Next conversation", &["down"], NextConversation),
        command("Previous conversation", &["up"], PreviousConversation),
        command("Close thread", &["panel"], CloseThread),
        command("Toggle unreads only", &["filter"], ToggleUnreadsOnly),
        command(
            "Star or unstar conversation",
            &["favorite", "pin"],
            ToggleStar,
        ),
        command("Mute or unmute conversation", &["silence"], ToggleMute),
        command("Hide or show conversation", &["remove"], ToggleHide),
        command("Collapse all groups", &["fold"], CollapseAll),
        command("Expand all groups", &["unfold"], ExpandAll),
        command(
            "Cycle theme mode",
            &["dark", "light", "appearance"],
            CycleTheme,
        ),
        command("Open settings", &["preferences", "config"], OpenSettings),
        command("Open log file", &["debug", "errors", "console"], OpenLog),
        command(
            "Report a bug…",
            &["issue", "problem", "feedback", "github", "crash"],
            ReportBug,
        ),
        command("Sign out", &["logout"], SignOut),
        command("Quit Snak", &["exit"], Quit),
    ];
    if sound_test {
        commands.push(command(
            "Sound test call",
            &["echo", "audio", "microphone", "test", "call"],
            SoundTestCall,
        ));
    }
    commands
}

impl Snak {
    pub fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut groups: Vec<(&str, Vec<(CommandItem, Entry)>)> =
            vec![("Commands", commands(self.offers_sound_test()))];

        let conversations = self
            .conversations()
            .iter()
            .map(|c| {
                let label = match c.group() {
                    Some(group) => format!("#{}  ·  {}", c.title, group.name),
                    None => c.title.clone(),
                };
                let mut keywords = vec![c.title.clone()];
                keywords.extend(c.group().map(|g| g.name.clone()));
                (
                    CommandItem::new().label(label).keywords(keywords),
                    Entry::Conversation(c.id.clone()),
                )
            })
            .collect();
        groups.push(("Conversations", conversations));

        if self.chooses_devices() {
            self.refresh_devices(cx);
            groups.push((DEVICES_GROUP, self.palette_device_rows()));
        }

        let themes = cx
            .global::<InstalledThemes>()
            .themes
            .iter()
            .map(|(name, dark)| {
                (
                    CommandItem::new()
                        .label(format!("Theme: {name}"))
                        .keywords(["theme".to_string(), name.clone()]),
                    Entry::Theme {
                        name: name.clone(),
                        dark: *dark,
                    },
                )
            })
            .collect();
        groups.push(("Themes", themes));

        let mut sections: Vec<(String, Vec<CommandItem>)> = Vec::new();
        let mut entries: Vec<Vec<Entry>> = Vec::new();
        for (label, items) in groups {
            let (items, section): (Vec<CommandItem>, Vec<Entry>) = items.into_iter().unzip();
            sections.push((label.to_string(), items));
            entries.push(section);
        }
        let lists = Rc::new(RefCell::new(PaletteLists { sections, entries }));
        self.palette_lists = Rc::downgrade(&lists);

        let palette = self.palette.clone();
        palette.update(cx, |state, cx| state.set_query("", window, cx));
        let owner = cx.weak_entity();
        let focus_on_mount = Rc::new(Cell::new(true));
        window.open_dialog(cx, move |dialog, _, _| {
            let palette = palette.clone();
            let owner = owner.clone();
            let lists = lists.clone();
            let focus_on_mount = focus_on_mount.clone();
            dialog
                .close_button(false)
                .p_0()
                .w(px(560.))
                .content(move |content, window, cx| {
                    if focus_on_mount.replace(false) {
                        let palette = palette.clone();
                        window.defer(cx, move |window, cx| {
                            palette.read(cx).focus_handle(cx).focus(window, cx);
                        });
                    }
                    // The dialog re-renders its content, so the list is rebuilt each time.
                    let command = lists.borrow().sections.iter().fold(
                        Command::new(&palette),
                        |command, (label, items)| {
                            command.group(
                                CommandGroup::new()
                                    .label(label.clone())
                                    .items(items.clone()),
                            )
                        },
                    );
                    let owner = owner.clone();
                    let lists = lists.clone();
                    let rebuilt = command
                        .bordered(false)
                        .max_h(px(420.))
                        .placeholder("Type a command, conversation or theme…")
                        .on_confirm(move |index: IndexPath, window, cx| {
                            let Some(entry) = lists
                                .borrow()
                                .entries
                                .get(index.section)
                                .and_then(|section| section.get(index.row))
                                .cloned()
                            else {
                                return;
                            };
                            window.close_dialog(cx);
                            owner
                                .update(cx, |snak, cx| snak.run_palette_entry(entry, window, cx))
                                .ok();
                        })
                        .footer(|state, _, cx| {
                            h_flex()
                                .px_3()
                                .py_1p5()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!("{} results", state.matched_count()))
                        });
                    content.child(rebuilt)
                })
        });
    }

    fn palette_device_rows(&self) -> Vec<(CommandItem, Entry)> {
        self.device_kinds()
            .into_iter()
            .flat_map(|kind| device_items(kind, self.device_options(kind)))
            .collect()
    }

    /// Lists like an open palette's device group, without the dialog,
    /// which needs a window root that UI tests don't have.
    #[cfg(all(test, feature = "calls"))]
    pub(crate) fn attach_test_palette(&mut self) -> Rc<RefCell<PaletteLists>> {
        let (items, entries): (Vec<CommandItem>, Vec<Entry>) =
            self.palette_device_rows().into_iter().unzip();
        let lists = Rc::new(RefCell::new(PaletteLists {
            sections: vec![(DEVICES_GROUP.to_string(), items)],
            entries: vec![entries],
        }));
        self.palette_lists = Rc::downgrade(&lists);
        lists
    }

    /// Swaps fresh device rows into the open palette, if there is one.
    pub(crate) fn refresh_palette_devices(&self, cx: &mut Context<Self>) {
        let Some(lists) = self.palette_lists.upgrade() else {
            return;
        };
        let (items, entries): (Vec<CommandItem>, Vec<Entry>) =
            self.palette_device_rows().into_iter().unzip();
        let mut lists = lists.borrow_mut();
        let Some(at) = lists
            .sections
            .iter()
            .position(|(label, _)| label == DEVICES_GROUP)
        else {
            return;
        };
        lists.sections[at].1 = items;
        if let Some(slot) = lists.entries.get_mut(at) {
            *slot = entries;
        }
        cx.refresh_windows();
    }

    fn run_palette_entry(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        match entry {
            // The palette dispatches from its dialog, which sits beside this
            // view rather than inside it, so view actions are re-sent from here.
            Entry::Action(action) => {
                let action = action();
                // App-level actions already ran from the palette's own dispatch.
                let global = action.as_any().is::<OpenLog>() || action.as_any().is::<Quit>();
                if !global {
                    self.focus_main(window, cx);
                    window.dispatch_action(action, cx);
                }
            }
            Entry::Conversation(id) => self.select(id, window, cx),
            Entry::Device { kind, name } => self.choose_device(kind, name, cx),
            Entry::Theme { name, dark } => {
                let current_is_dark = cx.theme().is_dark();
                Settings::update(cx, |s| {
                    if dark {
                        s.dark_theme = Some(name);
                    } else {
                        s.light_theme = Some(name);
                    }
                    // Picking a theme of the other mode should show it, not file it away.
                    if dark != current_is_dark {
                        s.appearance = if dark {
                            Appearance::Dark
                        } else {
                            Appearance::Light
                        };
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceKind, DeviceOption, Entry, commands, device_items};

    #[test]
    fn the_sound_test_command_shows_only_when_offered() {
        assert_eq!(commands(true).len(), commands(false).len() + 1);
    }

    #[test]
    fn device_rows_name_the_kind_and_mark_the_one_in_use() {
        let options = vec![
            DeviceOption {
                label: "System default".into(),
                name: None,
                checked: false,
            },
            DeviceOption {
                label: "Desk Camera".into(),
                name: Some("Desk Camera".into()),
                checked: true,
            },
        ];
        let items = device_items(DeviceKind::Camera, options);
        assert_eq!(items.len(), 2);
        assert!(matches!(
            &items[1].1,
            Entry::Device { kind: DeviceKind::Camera, name: Some(n) } if n == "Desk Camera"
        ));
        assert!(matches!(
            &items[0].1,
            Entry::Device {
                kind: DeviceKind::Camera,
                name: None
            }
        ));
    }
}
