//! The actions an agent may run through the devtools endpoint, in the demo
//! workspace only: with a real account the endpoint refuses every action,
//! since opening a conversation marks it read and the view toggles rewrite
//! prefs. Anything that sends, edits, signs out, quits, places a call or
//! writes the shared settings file stays off this list even in the demo.

use gpui_kit::Action;
use snak_chat::ConversationId;

/// One allowed action, parsed from a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    CommandPalette,
    JumpTo,
    NextConversation,
    PreviousConversation,
    CloseThread,
    ShowUnreads,
    ShowThreads,
    ShowTimeline,
    SearchMessages,
    ToggleUnreadsOnly,
    CollapseAll,
    ExpandAll,
    OpenSettings,
    NewDirectMessage,
    CloseDialog,
    OpenConversation(ConversationId),
}

/// Every allowed name, with what it does, as `actions` lists them.
pub const ALLOWED: &[(&str, &str)] = &[
    ("command_palette", "Open the command palette"),
    ("jump_to", "Focus the sidebar's jump-to field"),
    (
        "next_conversation",
        "Select the next conversation in the sidebar",
    ),
    (
        "previous_conversation",
        "Select the previous conversation in the sidebar",
    ),
    ("close_thread", "Close the open thread panel"),
    ("show_unreads", "Show the unreads view"),
    ("show_threads", "Show the threads view"),
    ("show_timeline", "Show the timeline"),
    ("search_messages", "Open message search"),
    (
        "toggle_unreads_only",
        "Toggle the sidebar's unreads-only filter",
    ),
    ("collapse_all", "Collapse every sidebar group"),
    ("expand_all", "Expand every sidebar group"),
    ("open_settings", "Open the settings window"),
    ("new_direct_message", "Open the new message dialog"),
    (
        "close_dialog",
        "Close the open dialog, such as the command palette",
    ),
    (
        "open_conversation",
        "Open the conversation given as conversation_id",
    ),
];

#[derive(Debug, PartialEq, Eq)]
pub enum ActionError {
    NotAllowed(String),
    MissingConversation,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAllowed(name) => write!(f, "action {name:?} is not on the allow-list"),
            Self::MissingConversation => f.write_str("open_conversation needs a conversation_id"),
        }
    }
}

impl AppAction {
    pub fn parse(name: &str, conversation_id: Option<&str>) -> Result<Self, ActionError> {
        Ok(match name {
            "command_palette" => Self::CommandPalette,
            "jump_to" => Self::JumpTo,
            "next_conversation" => Self::NextConversation,
            "previous_conversation" => Self::PreviousConversation,
            "close_thread" => Self::CloseThread,
            "show_unreads" => Self::ShowUnreads,
            "show_threads" => Self::ShowThreads,
            "show_timeline" => Self::ShowTimeline,
            "search_messages" => Self::SearchMessages,
            "toggle_unreads_only" => Self::ToggleUnreadsOnly,
            "collapse_all" => Self::CollapseAll,
            "expand_all" => Self::ExpandAll,
            "open_settings" => Self::OpenSettings,
            "new_direct_message" => Self::NewDirectMessage,
            "close_dialog" => Self::CloseDialog,
            "open_conversation" => match conversation_id.filter(|id| !id.is_empty()) {
                Some(id) => Self::OpenConversation(ConversationId(id.to_string())),
                None => return Err(ActionError::MissingConversation),
            },
            other => return Err(ActionError::NotAllowed(other.chars().take(64).collect())),
        })
    }

    /// The GPUI action to dispatch, for the ones Snak binds to a key or menu.
    pub fn gpui_action(&self) -> Option<Box<dyn Action>> {
        Some(match self {
            Self::CommandPalette => Box::new(crate::CommandPalette),
            Self::JumpTo => Box::new(crate::JumpTo),
            Self::NextConversation => Box::new(crate::NextConversation),
            Self::PreviousConversation => Box::new(crate::PreviousConversation),
            Self::CloseThread => Box::new(crate::CloseThread),
            Self::ShowUnreads => Box::new(crate::ShowUnreads),
            Self::ShowThreads => Box::new(crate::ShowThreads),
            Self::ShowTimeline => Box::new(crate::ShowTimeline),
            Self::SearchMessages => Box::new(crate::SearchMessages),
            Self::ToggleUnreadsOnly => Box::new(crate::ToggleUnreadsOnly),
            Self::CollapseAll => Box::new(crate::CollapseAll),
            Self::ExpandAll => Box::new(crate::ExpandAll),
            Self::OpenSettings => Box::new(crate::OpenSettings),
            Self::NewDirectMessage => Box::new(crate::NewDirectMessage),
            Self::CloseDialog | Self::OpenConversation(_) => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_name_parses() {
        for (name, _) in ALLOWED {
            assert!(
                AppAction::parse(name, Some("eng-backend")).is_ok(),
                "{name} is listed but doesn't parse"
            );
        }
    }

    #[test]
    fn actions_that_send_quit_or_sign_out_are_refused() {
        for name in [
            "quit",
            "sign_out",
            "edit_last_message",
            "sound_test_call",
            "cycle_theme",
            "toggle_star",
            "open_log",
            "Quit",
            "",
        ] {
            assert!(matches!(
                AppAction::parse(name, None),
                Err(ActionError::NotAllowed(_))
            ));
        }
    }

    #[test]
    fn open_conversation_needs_an_id() {
        assert_eq!(
            AppAction::parse("open_conversation", None),
            Err(ActionError::MissingConversation)
        );
        assert_eq!(
            AppAction::parse("open_conversation", Some("")),
            Err(ActionError::MissingConversation)
        );
        assert_eq!(
            AppAction::parse("open_conversation", Some("dm-maja")),
            Ok(AppAction::OpenConversation(ConversationId(
                "dm-maja".into()
            )))
        );
    }

    #[test]
    fn a_refused_name_is_cut_short_in_the_error() {
        let long = "x".repeat(10_000);
        let Err(ActionError::NotAllowed(shown)) = AppAction::parse(&long, None) else {
            panic!("a long name parsed");
        };
        assert_eq!(shown.len(), 64);
    }
}
