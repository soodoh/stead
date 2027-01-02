//! Every action a key can have, with its name in `config.toml` and its line in the help.

/// Declares [`Action`] from one table, so that no action can lack a name or a description.
macro_rules! actions {
    (
        $($own:ident $own_name:literal $own_text:literal,)+
    ) => {
        /// Something a key does. The order is the order in the help.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Action {
            $(#[doc = $own_text] $own,)+
            /// Go to the Thread at this place in the list, from 1 to 9
            OpenThread(u8),
            /// Go to the Tab with this number, from 1 to 9
            ShowTab(u8),
        }

        impl Action {
            /// Every action there is, in the order of the help.
            pub fn all() -> impl Iterator<Item = Self> {
                [$(Self::$own),+]
                    .into_iter()
                    .chain((1..=9).map(Self::OpenThread))
                    .chain((1..=9).map(Self::ShowTab))
            }

            /// Its name in `config.toml`.
            pub fn name(self) -> String {
                match self {
                    $(Self::$own => $own_name.to_owned(),)+
                    Self::OpenThread(number) => format!("open_thread_{number}"),
                    Self::ShowTab(number) => format!("show_tab_{number}"),
                }
            }

            /// What it does, for the help.
            pub fn description(self) -> String {
                match self {
                    $(Self::$own => $own_text.to_owned(),)+
                    Self::OpenThread(number) => format!("Go to Thread {number}"),
                    Self::ShowTab(number) => format!("Go to Tab {number}"),
                }
            }
        }
    };
}

actions! {
    // Threads
    NextThread "next_thread" "Next Thread",
    PreviousThread "previous_thread" "Previous Thread",
    NextNeedsYou "next_needs_you" "Next Thread that needs you",
    PreviousNeedsYou "previous_needs_you" "Previous Thread that needs you",
    LastThread "last_thread" "Back to the last Thread",
    PickThread "pick_thread" "Pick a Thread",
    NewThread "new_thread" "New Thread",

    // Projects
    NextProject "next_project" "Next Project",
    PreviousProject "previous_project" "Previous Project",
    PickProject "pick_project" "Pick a Project",

    // The shell
    ToggleSidebar "toggle_sidebar" "Show or hide the sidebar",
    ThreadOptions "thread_options" "Thread options",
    PickFile "pick_file" "Pick a file to edit",
    ShowRunningWork "show_running_work" "List what runs, to stop it",
    Help "help" "Show the keys",
    SendPrefix "send_prefix" "Send the prefix key itself",
    Quit "quit" "Quit; Steady keeps running",
    StartSteady "start_steady" "Start Steady after it stopped on request",
    NextRegion "next_region" "Focus the next region",
    NextPageTab "next_page_tab" "Next tab of the page",
    PreviousPageTab "previous_page_tab" "Previous tab of the page",
    SearchPage "search_page" "Search the page",
    FilterPage "filter_page" "Filter the page",
    OpenLink "open_link" "Open the link in the browser",
    ToggleUsageShow "toggle_usage_show" "Switch between left and used",
    ToggleUsageUnit "toggle_usage_unit" "Switch between cost and tokens",
    ToggleUsageBreakdown "toggle_usage_breakdown" "Switch between Model and Day",

    // Settings
    ConversationSettings "conversation_settings" "What the conversation shows",
    OverrideSetting "override_setting" "Set it for the Project alone",
    ClearSetting "clear_setting" "Clear it, or remove an entry or a profile",
    AddProfile "add_profile" "Add a Harness profile",
    RenameProfile "rename_profile" "Rename the Harness profile",
    SignIn "sign_in" "Sign in to the Harness",

    // The composer
    Send "send" "Send the message",
    Newline "newline" "New line",
    PasteClipboard "paste_clipboard" "Paste an image or text from the clipboard",
    OpenChip "open_chip" "Open the attachment under the cursor",
    NormalMode "normal_mode" "NORMAL mode",
    FocusConversation "focus_conversation" "Focus the conversation",
    FocusComposer "focus_composer" "Write in the composer",
    SendOtherWay "send_other_way" "Send the other way, queue or steer",
    EditPending "edit_pending" "Edit a Pending message, the newest first",
    EditNewerPending "edit_newer_pending" "Edit a newer Pending message, or the Draft",
    SelectPending "select_pending" "Select a Pending message",
    EditMessage "edit_message" "Edit the selected Pending message",
    CancelMessage "cancel_message" "Cancel the Pending message",
    MoveMessageDown "move_message_down" "Move the queued message down",
    MoveMessageUp "move_message_up" "Move the queued message up",
    SendMessageNow "send_message_now" "Send the Pending message now",
    Approve "approve" "Approve the open request",
    AlwaysAllow "always_allow" "Always allow the open request",
    Deny "deny" "Deny the open request",
    PreviousQuestion "previous_question" "Back to the previous question",
    SkipQuestion "skip_question" "Skip the optional question",
    DismissQuestion "dismiss_question" "Dismiss the question to reply in the Thread",
    CycleMode "cycle_mode" "Cycle supervised, accept edits and plan",
    QuitIfEmpty "quit_if_empty" "Quit if empty, else delete forward",
    Cancel "cancel" "Leave INSERT, stop, clear or quit",
    StopTurn "stop_turn" "Stop the Turn",

    // Lists and the conversation
    SelectNext "select_next" "Down",
    SelectPrevious "select_previous" "Up",
    SelectFirst "select_first" "To the top",
    SelectLast "select_last" "To the bottom",
    Open "open" "Open or choose",
    Fold "fold" "Fold, or unfold a group",
    Close "close" "Close",
    OpenDiffInPager "open_diff_in_pager" "Open the diff in $PAGER",
    EditInEditor "edit_in_editor" "Edit in $EDITOR",
    PinThread "pin_thread" "Pin or unpin the Thread",
    RenameThread "rename_thread" "Rename the Thread",
    RegenerateThreadTitle "regenerate_thread_title" "Regenerate the Thread title",
    ArchiveThread "archive_thread" "Archive or unarchive the Thread",
    ArchiveOrDeleteThread "archive_or_delete_thread" "Archive or delete the Thread",
    Find "find" "Find in the Thread",
    FindNext "find_next" "Next match, further up",
    FindPrevious "find_previous" "Previous match, further down",
    CopyItem "copy_item" "Copy the item",
    CopyThreadId "copy_thread_id" "Copy the Thread id",
    ForkThread "fork_thread" "Fork from the item",
    RewindThread "rewind_thread" "Rewind to the item",
    EditFromHere "edit_from_here" "Edit from here",
    ImplementPlan "implement_plan" "Implement the plan",
    OpenAll "open_all" "Open or fold every finished Turn",
    Peek "peek" "Peek at a Subagent",
    MoreOutputLines "more_output_lines" "More lines of live output",
    FewerOutputLines "fewer_output_lines" "Fewer lines of live output",
    LeaveSubagent "leave_subagent" "Leave the Subagent View",
    StopSubagent "stop_subagent" "Stop the Subagent",
    BackgroundSubagent "background_subagent" "Move the Subagent to the background",
    SteerSubagent "steer_subagent" "Steer the Subagent",

    // Terminals
    ToggleTerminalPane "toggle_terminal_pane" "Show or hide the conversation's terminal Pane",
    SplitBeside "split_beside" "Split, or open the conversation's Pane, beside",
    SplitBelow "split_below" "Split, or open the conversation's Pane, below",
    ClosePane "close_pane" "Close the Pane",
    ZoomPane "zoom_pane" "Zoom the Pane",
    FocusPaneLeft "focus_pane_left" "To the Pane on the left",
    FocusPaneDown "focus_pane_down" "To the Pane below",
    FocusPaneUp "focus_pane_up" "To the Pane above",
    FocusPaneRight "focus_pane_right" "To the Pane on the right",
    NewTab "new_tab" "New terminal Tab",
    NextTab "next_tab" "Next Tab",
    PreviousTab "previous_tab" "Previous Tab",
    MoveTabLeft "move_tab_left" "Move the Tab left",
    MoveTabRight "move_tab_right" "Move the Tab right",
    RestartTerminal "restart_terminal" "Restart the Terminal",
    CloseTerminal "close_terminal" "Close the Terminal",
    LeaveTerminal "leave_terminal" "Leave the Terminal for the composer",
    CopyMode "copy_mode" "Copy mode, in a Terminal or the conversation",
    QuickSelect "quick_select" "Quick select, to copy or paste what is on the screen",
    EditScrollback "edit_scrollback" "Open the scrollback in $EDITOR",
    NextPane "next_pane" "Next Pane",
    LastPane "last_pane" "Back to the last Pane",
    SwapPaneLeft "swap_pane_left" "Swap with the Pane on the left",
    SwapPaneDown "swap_pane_down" "Swap with the Pane below",
    SwapPaneUp "swap_pane_up" "Swap with the Pane above",
    SwapPaneRight "swap_pane_right" "Swap with the Pane on the right",
    MovePaneToNewTab "move_pane_to_new_tab" "Move the Pane to a new Tab",
    RenameTab "rename_tab" "Rename the Tab",
    CloseTab "close_tab" "Close the Tab",
    ResizeMode "resize_mode" "Resize Panes",
    ResizeLeft "resize_left" "Move the border left",
    ResizeDown "resize_down" "Move the border down",
    ResizeUp "resize_up" "Move the border up",
    ResizeRight "resize_right" "Move the border right",
    ResizeLeftBy5 "resize_left_by_5" "Move the border 5 cells left",
    ResizeDownBy5 "resize_down_by_5" "Move the border 5 cells down",
    ResizeUpBy5 "resize_up_by_5" "Move the border 5 cells up",
    ResizeRightBy5 "resize_right_by_5" "Move the border 5 cells right",
    LeaveResizeMode "leave_resize_mode" "Leave resize mode",
}
