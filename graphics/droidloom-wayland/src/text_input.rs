//! Headless Android IME sessions mapped to ordinary Wayland text-input-v3.

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use droidloom_denial_ipc::identity::{aid, is_android};
use serde::{Deserialize, Serialize};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ZwpTextInputV3},
};

use super::keyboard_layout::Hint;
use super::{App, TaskObjectId};

const MAX_RECORD: usize = 16_384;

mod panel;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Editor {
    session: u64,
    #[serde(default)]
    show_request: u64,
    task: u64,
    active: bool,
    input_type: u32,
    #[serde(default)]
    ime_options: u32,
    #[serde(default)]
    action_id: i32,
    #[serde(default)]
    surrounding: Option<String>,
    #[serde(default)]
    cursor: i32,
    #[serde(default)]
    anchor: i32,
}

impl Editor {
    fn needs_enable(&self, previous: Option<&Self>) -> bool {
        previous.is_none_or(|old| old.task != self.task || old.session != self.session)
    }

    fn same_lifecycle(&self, other: &Self) -> bool {
        self.session == other.session
            && self.show_request == other.show_request
            && self.task == other.task
            && self.active == other.active
            && self.input_type == other.input_type
            && self.ime_options == other.ime_options
            && self.action_id == other.action_id
    }
}

#[derive(Default, Serialize)]
struct Edit {
    session: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preedit: Option<String>,
    before: u32,
    after: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    dismiss: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    show_request: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    perform_action: Option<bool>,
}

pub(super) struct TextInput {
    listener: UnixListener,
    path: PathBuf,
    client: Option<UnixStream>,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    pub manager: Option<ZwpTextInputManagerV3>,
    pub resource: Option<ZwpTextInputV3>,
    pub entered: Option<TaskObjectId>,
    editor: Option<Editor>,
    enabled: Option<Editor>,
    serial: u32,
    lifecycle_serial: u32,
    edit: Edit,
    /// The last edit left a preedit in this editor.
    composing: bool,
    last_touch: Option<std::time::Instant>,
    panel_manager: Option<panel::DenialTextInputPanelManagerV1>,
    panel: Option<panel::DenialTextInputPanelV1>,
    dismissed: Option<Editor>,
    /// The host keyboard's layout, given to the input method on each
    /// connection and whenever it changes.
    keyboard_layout: Option<Hint>,
}

impl TextInput {
    pub fn remove_resource(&mut self) {
        if let Some(panel) = self.panel.take() {
            panel.destroy();
        }
        self.entered = None;
        self.update(None);
        if let Some(resource) = self.resource.take() {
            resource.destroy();
        }
        self.serial = 0;
        self.lifecycle_serial = 0;
    }

    pub fn new(path: PathBuf, manager: Option<ZwpTextInputManagerV3>) -> io::Result<Self> {
        // The parent is the same private directory checked for the main endpoint.
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(&path)?,
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        // The host parent is 0700; the guest mounts this only in a system-owned
        // 0700 directory. The host owner may differ from Android system UID 1000.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path,
            client: None,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            manager,
            resource: None,
            entered: None,
            editor: None,
            enabled: None,
            serial: 0,
            lifecycle_serial: 0,
            edit: Edit::default(),
            composing: false,
            last_touch: None,
            panel_manager: None,
            panel: None,
            dismissed: None,
            keyboard_layout: None,
        })
    }

    pub fn bind_panel_feedback(
        &mut self,
        globals: &wayland_client::globals::GlobalList,
        qh: &QueueHandle<App>,
    ) {
        self.panel_manager = globals.bind(qh, 1..=2, ()).ok();
    }

    pub fn attach_panel_feedback(&mut self, qh: &QueueHandle<App>) {
        if let (Some(manager), Some(input)) = (&self.panel_manager, &self.resource) {
            self.panel = Some(manager.get_panel(input, qh, ()));
        }
    }

    fn serial_in_lifecycle(&self, serial: u32) -> bool {
        if self.lifecycle_serial == 0 {
            return serial == self.serial;
        }
        serial.wrapping_sub(self.lifecycle_serial)
            <= self.serial.wrapping_sub(self.lifecycle_serial)
    }

    fn dismiss(&mut self, serial: u32) {
        let Some(editor) = self.enabled.clone() else { return };
        if !self.serial_in_lifecycle(serial)
            || !self
                .editor
                .as_ref()
                .is_some_and(|current| current.same_lifecycle(&editor))
            || self
                .dismissed
                .as_ref()
                .is_some_and(|dismissed| dismissed.same_lifecycle(&editor))
        {
            return;
        }
        let session = editor.session;
        let show_request = editor.show_request;
        self.dismissed = Some(editor);
        self.edit = Edit::default();
        self.queue_edit(&Edit {
            session,
            dismiss: Some(true),
            show_request: Some(show_request),
            ..Edit::default()
        });
        if droidloom_timing::traced(droidloom_timing::Diagnostic::Input) {
            eprintln!("Droidloom host panel dismissed session={session} serial={serial}");
        }
    }

    pub fn fds(&self) -> impl Iterator<Item = (RawFd, i16)> + '_ {
        std::iter::once((self.listener.as_fd().as_raw_fd(), libc::POLLIN)).chain(
            self.client.iter().map(|client| {
                (
                    client.as_fd().as_raw_fd(),
                    libc::POLLIN
                        | if self.outgoing.is_empty() {
                            0
                        } else {
                            libc::POLLOUT
                        },
                )
            }),
        )
    }

    pub fn note_touch(&mut self) {
        self.last_touch = Some(std::time::Instant::now());
    }

    pub fn pump(&mut self) -> io::Result<()> {
        match self.listener.accept() {
            Ok((client, _)) => {
                if !is_android(&client, aid::SYSTEM)? {
                    return Ok(());
                }
                self.disconnect();
                client.set_nonblocking(true)?;
                self.client = Some(client);
                self.queue_keyboard_layout();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        let Some(client) = self.client.as_mut() else {
            return Ok(());
        };
        let mut bytes = [0; 4096];
        // Bounded per dispatch: text input cannot starve presentation.
        match client.read(&mut bytes) {
            Ok(0) => {
                self.disconnect();
                return Ok(());
            }
            Ok(count) => self.incoming.extend_from_slice(&bytes[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if self.incoming.len() > MAX_RECORD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        while let Some(end) = self.incoming.iter().position(|byte| *byte == b'\n') {
            let editor: Editor = serde_json::from_slice(&self.incoming[..end])
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            self.incoming.drain(..=end);
            self.editor = Some(editor);
        }
        if !self.outgoing.is_empty() {
            match client.write(&self.outgoing) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => {
                    self.outgoing.drain(..count);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn disconnect(&mut self) {
        self.dismissed = None;
        self.client = None;
        self.editor = None;
        self.incoming.clear();
        self.outgoing.clear();
        self.edit = Edit::default();
        self.update(None);
    }

    pub fn update(&mut self, focused_task: Option<u64>) {
        let desired = self.editor.as_ref().filter(|editor| {
            editor.active
                && editor.task != 0
                && Some(editor.task) == focused_task
                && self.entered.is_some()
        }).cloned();
        if desired == self.enabled {
            return;
        }
        let previous = self.enabled.take();
        let lifecycle_changed = match (&desired, &previous) {
            (Some(next), Some(old)) => !next.same_lifecycle(old),
            _ => true,
        };
        if lifecycle_changed {
            self.edit = Edit::default();
            self.composing = false;
        }
        self.enabled = desired.clone();
        let Some(resource) = &self.resource else {
            self.enabled = None;
            return;
        };
        if let Some(editor) = desired.as_ref() {
            // Android reports both startInput and showSoftInput for one tap.
            // Re-enabling consumes the compositor's touch authorization twice
            // and dismisses the panel immediately. A show request refreshes
            // the existing editor, without resetting its Wayland lifecycle.
            if editor.needs_enable(previous.as_ref()) {
                resource.enable();
            }
            let (enter, submits) =
                enter_action(editor.input_type, editor.ime_options, editor.action_id);
            let (hint, purpose) =
                content_type(editor.input_type, editor.ime_options, editor.action_id);
            resource.set_content_type(hint, purpose);
            if resource.version() >= 2 {
                let actions = if submits {
                    (zwp_text_input_v3::Action::Submit as u32)
                        .to_ne_bytes()
                        .to_vec()
                } else {
                    Vec::new()
                };
                resource.set_available_actions(actions);
            }
            if let Some(panel) = &self.panel
                && panel.version() >= 2
            {
                panel.set_enter_action(enter);
            }
            if purpose != zwp_text_input_v3::ContentPurpose::Password
                && let Some(surrounding) = editor.surrounding.as_deref()
                && valid_surrounding(surrounding, editor.cursor, editor.anchor)
            {
                resource.set_surrounding_text(surrounding.to_owned(), editor.cursor, editor.anchor);
            }
        } else {
            resource.disable();
        }
        resource.commit();
        self.serial = self.serial.wrapping_add(1);
        if lifecycle_changed {
            self.lifecycle_serial = self.serial;
        }
        if droidloom_timing::traced(droidloom_timing::Diagnostic::Input) {
            eprintln!(
                "Droidloom text-input editor={desired:?} focused_task={focused_task:?} serial={} touch_age_ms={:?}",
                self.serial,
                self.last_touch.map(|touch| touch.elapsed().as_millis())
            );
        }
    }

    fn done(&mut self, serial: u32) {
        let mut edit = std::mem::take(&mut self.edit);
        let Some(editor) = self.enabled.as_ref() else { return };
        if !self.serial_in_lifecycle(serial)
            || !self
                .editor
                .as_ref()
                .is_some_and(|current| current.same_lifecycle(editor))
        {
            return;
        }
        // A done without a preedit removes the last one. fcitx says nothing
        // else when the last letter of a composition is deleted; a commit
        // takes the preedit's place in Android by itself.
        if self.composing && edit.preedit.is_none() && edit.commit.is_none() {
            edit.preedit = Some(String::new());
        }
        self.composing = edit.preedit.as_ref().is_some_and(|text| !text.is_empty());
        if edit.commit.is_none()
            && edit.preedit.is_none()
            && edit.before == 0
            && edit.after == 0
            && edit.perform_action.is_none()
        {
            return;
        }
        edit.session = editor.session;
        self.queue_edit(&edit);
    }

    /// Android types the host keyboard in the layout Android names for it.
    pub fn set_keyboard_layout(&mut self, layout: Option<Hint>) {
        if layout.is_none() || layout == self.keyboard_layout {
            return;
        }
        self.keyboard_layout = layout;
        if self.client.is_some() {
            self.queue_keyboard_layout();
        }
    }

    fn queue_keyboard_layout(&mut self) {
        if let Some(layout) = self.keyboard_layout {
            self.queue(&serde_json::json!({
                "keyboard_layout": { "language": layout.language, "type": layout.kind }
            }));
        }
    }

    fn queue_edit(&mut self, edit: &Edit) {
        self.queue(edit);
    }

    fn queue(&mut self, record: &impl Serialize) {
        if let Ok(mut bytes) = serde_json::to_vec(record) {
            bytes.push(b'\n');
            if self.outgoing.len() + bytes.len() <= MAX_RECORD {
                self.outgoing.extend(bytes);
            } else {
                self.disconnect();
            }
        }
    }
}

impl Drop for TextInput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn valid_surrounding(text: &str, cursor: i32, anchor: i32) -> bool {
    if text.len() > 4000 {
        return false;
    }
    let (Ok(cursor), Ok(anchor)) = (usize::try_from(cursor), usize::try_from(anchor)) else {
        return false;
    };
    cursor <= text.len()
        && anchor <= text.len()
        && text.is_char_boundary(cursor)
        && text.is_char_boundary(anchor)
}

fn enter_action(input_type: u32, ime_options: u32, action_id: i32) -> (panel::EnterAction, bool) {
    use panel::EnterAction;
    const TYPE_CLASS_TEXT: u32 = 1;
    const TYPE_TEXT_FLAG_MULTI_LINE: u32 = 0x2_0000;
    const IME_MASK_ACTION: u32 = 0xff;
    const IME_ACTION_GO: u32 = 2;
    const IME_ACTION_SEARCH: u32 = 3;
    const IME_ACTION_SEND: u32 = 4;
    const IME_ACTION_NEXT: u32 = 5;
    const IME_ACTION_DONE: u32 = 6;
    const IME_ACTION_PREVIOUS: u32 = 7;
    const IME_FLAG_NO_ENTER_ACTION: u32 = 0x4000_0000;

    // Only TYPE_TEXT_FLAG_MULTI_LINE makes an Android field multi-line;
    // TYPE_TEXT_FLAG_IME_MULTI_LINE (0x4_0000) only asks fullscreen IMEs to
    // wrap text and is commonly set on single-line search boxes.
    let multiline =
        (input_type & 0xf) == TYPE_CLASS_TEXT && (input_type & TYPE_TEXT_FLAG_MULTI_LINE) != 0;
    let no_enter_action = (ime_options & IME_FLAG_NO_ENTER_ACTION) != 0;
    if !no_enter_action {
        match ime_options & IME_MASK_ACTION {
            IME_ACTION_GO => return (EnterAction::Go, true),
            IME_ACTION_SEARCH => return (EnterAction::Search, true),
            IME_ACTION_SEND => return (EnterAction::Send, true),
            IME_ACTION_NEXT => return (EnterAction::Next, true),
            IME_ACTION_DONE => return (EnterAction::Done, true),
            IME_ACTION_PREVIOUS => return (EnterAction::Previous, true),
            _ if action_id != 0 => return (EnterAction::Done, true),
            _ => {}
        }
    }
    if multiline {
        (EnterAction::Newline, false)
    } else {
        (EnterAction::Default, false)
    }
}

fn content_type(
    input_type: u32,
    ime_options: u32,
    action_id: i32,
) -> (
    zwp_text_input_v3::ContentHint,
    zwp_text_input_v3::ContentPurpose,
) {
    use zwp_text_input_v3::{ContentHint as H, ContentPurpose as P};
    let class = input_type & 0xf;
    let variation = input_type & 0xff0;
    if (class == 1 && matches!(variation, 0x80 | 0x90 | 0xe0)) || (class == 2 && variation == 0x10)
    {
        return (H::HiddenText | H::SensitiveData, P::Password);
    }
    let purpose = match (class, variation) {
        (2, _) => P::Number,
        (3, _) => P::Phone,
        (1, 0x10) => P::Url,
        (1, 0x20 | 0xd0) => P::Email,
        (1, 0x60) => P::Name,
        (4, 0x10) => P::Date,
        (4, 0x20) => P::Time,
        (4, _) => P::Datetime,
        _ => P::Normal,
    };
    let mut hint = H::empty();
    if class == 1 {
        if input_type & 0x1000 != 0 {
            hint |= H::Uppercase;
        }
        if input_type & 0x2000 != 0 {
            hint |= H::Titlecase;
        }
        if input_type & 0x4000 != 0 {
            hint |= H::AutoCapitalization;
        }
        let no_suggestions = input_type & 0x8_0000 != 0 || variation == 0xb0;
        if !no_suggestions {
            if input_type & 0x8000 != 0 || (purpose == P::Normal && input_type & 0x4000 != 0) {
                hint |= H::Spellcheck;
            }
            if input_type & 0x1_0000 != 0 {
                hint |= H::Completion;
            }
        }
        // Only mark Multiline when Enter should insert a line break rather
        // than run an explicit IME action (search, go, send, next, done).
        if enter_action(input_type, ime_options, action_id).0 == panel::EnterAction::Newline {
            hint |= H::Multiline;
        }
    }
    (hint, purpose)
}

impl Dispatch<ZwpTextInputV3, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                state.text_input.entered = state.task_for_surface(&surface);
                state.update_text_input();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                state.text_input.entered = None;
                state.text_input.update(None);
            }
            zwp_text_input_v3::Event::CommitString { text } => state.text_input.edit.commit = text,
            zwp_text_input_v3::Event::PreeditString { text, .. } => {
                state.text_input.edit.preedit = Some(text.unwrap_or_default());
            }
            zwp_text_input_v3::Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                state.text_input.edit.before = before_length;
                state.text_input.edit.after = after_length;
            }
            zwp_text_input_v3::Event::Action { action, .. } => {
                if action == WEnum::Value(zwp_text_input_v3::Action::Submit) {
                    state.text_input.edit.perform_action = Some(true);
                }
            }
            zwp_text_input_v3::Event::Done { serial } => state.text_input.done(serial),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(App: ignore ZwpTextInputManagerV3);

#[cfg(test)]
mod tests {
    use super::*;

    fn editor_with(session: u64, show_request: u64, task: u64, input_type: u32) -> Editor {
        Editor {
            session,
            show_request,
            task,
            active: true,
            input_type,
            ime_options: 0,
            action_id: 0,
            surrounding: None,
            cursor: 0,
            anchor: 0,
        }
    }

    #[test]
    fn dismissal_is_session_bound_idempotent_and_does_not_submit_text() {
        let mut input = fixture();
        let editor = editor_with(8, 4, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor.clone());
        input.serial = 3;
        input.dismiss(2);
        assert!(input.outgoing.is_empty());
        input.dismiss(3);
        let message: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(message["dismiss"], true);
        assert_eq!(message["session"], 8);
        assert_eq!(message["show_request"], 4);
        assert!(message.get("commit").is_none());
        input.outgoing.clear();
        input.dismiss(3);
        assert!(input.outgoing.is_empty());
        input.editor = Some(Editor {
            show_request: 5,
            ..editor
        });
        input.dismiss(3);
        assert!(input.outgoing.is_empty());
        input.enabled = input.editor.clone();
        input.serial = 4;
        input.dismiss(4);
        assert!(!input.outgoing.is_empty());
    }

    #[test]
    fn showing_an_existing_editor_does_not_reenable_it() {
        let started = editor_with(1, 0, 10, 1);
        let shown = Editor {
            show_request: 1,
            ..started.clone()
        };
        let reshown = Editor {
            show_request: 2,
            ..started.clone()
        };
        assert!(started.needs_enable(None));
        assert_ne!(started, shown); // A fresh show still sends a state commit.
        assert!(!shown.needs_enable(Some(&started)));
        assert!(!reshown.needs_enable(Some(&shown)));
        assert!(
            Editor {
                session: 2,
                ..shown.clone()
            }
            .needs_enable(Some(&shown))
        );
        assert!(
            Editor {
                task: 11,
                ..shown.clone()
            }
            .needs_enable(Some(&shown))
        );
    }

    fn fixture() -> TextInput {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        TextInput::new(
            std::env::temp_dir().join(format!("droidloom-text-{}-{id}.sock", std::process::id())),
            None,
        )
        .unwrap()
    }

    #[test]
    fn edits_are_committed_as_one_session_bound_transaction() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor);
        input.serial = 3;
        input.edit.commit = Some("caffè 🦊".into());
        input.edit.before = 2;
        input.done(3);
        let edit: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(edit["session"], 8);
        assert_eq!(edit["commit"], "caffè 🦊");
        assert_eq!(edit["before"], 2);
    }

    #[test]
    fn a_done_alone_removes_the_preedit_once() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor.clone());
        input.serial = 3;
        let done = |input: &mut TextInput| {
            input.outgoing.clear();
            input.done(3);
            serde_json::from_slice::<serde_json::Value>(&input.outgoing).ok()
        };

        input.edit.preedit = Some("n".into());
        assert_eq!(done(&mut input).unwrap()["preedit"], "n");
        assert_eq!(done(&mut input).unwrap()["preedit"], "");
        assert_eq!(done(&mut input), None);

        // A commit takes the preedit's place; nothing is left to remove.
        input.edit.preedit = Some("ni".into());
        done(&mut input);
        input.edit.commit = Some("你".into());
        assert!(done(&mut input).unwrap().get("preedit").is_none());
        assert_eq!(done(&mut input), None);
    }

    #[test]
    fn another_editor_does_not_inherit_a_preedit() {
        let mut input = fixture();
        input.composing = true;
        input.enabled = Some(editor_with(8, 0, 143, 1));
        input.editor = Some(editor_with(9, 0, 143, 1));
        input.update(None);
        assert!(!input.composing);
    }

    #[test]
    fn surrounding_text_updates_keep_in_flight_edits_within_the_same_lifecycle() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(Editor {
            surrounding: Some("stai".into()),
            cursor: 4,
            anchor: 4,
            ..editor.clone()
        });
        input.enabled = Some(editor);
        input.lifecycle_serial = 3;
        input.serial = 5;
        input.edit.commit = Some("stain?".into());
        input.edit.before = 4;
        input.done(3);
        let edit: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(edit["commit"], "stain?");
        assert_eq!(edit["before"], 4);
        input.outgoing.clear();
        input.edit.commit = Some("stale".into());
        input.done(2);
        assert!(input.outgoing.is_empty());
    }

    #[test]
    fn old_done_or_changed_android_editor_never_receives_text() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor.clone());
        input.serial = 3;
        input.edit.commit = Some("stale".into());
        input.done(2);
        assert!(input.outgoing.is_empty());
        input.editor = Some(Editor {
            session: 9,
            ..editor
        });
        input.edit.commit = Some("wrong editor".into());
        input.done(3);
        assert!(input.outgoing.is_empty());
        input.disconnect();
        assert!(input.enabled.is_none());
    }

    #[test]
    fn fragmented_editor_records_wait_for_the_complete_message() {
        let mut input = fixture();
        let (server, mut client) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        input.client = Some(server);
        client.write_all(b"{\"session\":1,\"task\":143,").unwrap();
        input.pump().unwrap();
        assert!(input.editor.is_none());
        client
            .write_all(b"\"active\":true,\"input_type\":1}\n")
            .unwrap();
        input.pump().unwrap();
        assert_eq!(input.editor.as_ref().unwrap().task, 143);
        drop(client);
        input.pump().unwrap();
        assert!(input.editor.is_none());
    }

    #[test]
    fn android_editor_purposes_capitalization_and_password_privacy() {
        use zwp_text_input_v3::{ContentHint as H, ContentPurpose as P};
        assert_eq!(content_type(0x21, 0, 0).1, P::Email);
        assert_eq!(content_type(3, 0, 0).1, P::Phone);
        assert_eq!(content_type(2, 0, 0).1, P::Number);
        assert_eq!(content_type(0x61, 0, 0), (H::empty(), P::Name));
        assert_eq!(content_type(0x2_0001, 0, 0), (H::Multiline, P::Normal));
        // TYPE_TEXT_FLAG_IME_MULTI_LINE alone does not turn a field into multiline.
        assert_eq!(content_type(0x4_0001, 0, 0), (H::empty(), P::Normal));
        assert_eq!(content_type(0x2_0002, 0, 0).0, H::empty());
        assert_eq!(
            content_type(0x2_c001, 0, 0),
            (
                H::AutoCapitalization | H::Spellcheck | H::Multiline,
                P::Normal
            )
        );
        assert_eq!(
            content_type(0x2_4001, 0, 0),
            (
                H::AutoCapitalization | H::Spellcheck | H::Multiline,
                P::Normal
            )
        );
        assert_eq!(
            content_type(0x8_4001, 0, 0),
            (H::AutoCapitalization, P::Normal)
        );
        assert_eq!(content_type(0x2001, 0, 0), (H::Titlecase, P::Normal));
        assert_eq!(content_type(0x1001, 0, 0), (H::Uppercase, P::Normal));
        assert_eq!(content_type(0x8001, 0, 0), (H::Spellcheck, P::Normal));
        assert_eq!(content_type(0x1_0001, 0, 0), (H::Completion, P::Normal));
        for value in [0x81, 0x91, 0xe1, 0x12] {
            assert_eq!(
                content_type(value, 0, 0),
                (H::HiddenText | H::SensitiveData, P::Password)
            );
        }
    }

    #[test]
    fn android_enter_actions_distinguish_search_submit_and_chat_newline() {
        use panel::EnterAction as A;
        use zwp_text_input_v3::{ContentHint as H, ContentPurpose as P};
        const NO_ENTER: u32 = 0x4000_0000;

        // Search box (even with IME_MULTI_LINE or MULTI_LINE when NO_ENTER_ACTION is clear).
        assert_eq!(enter_action(0x1, 3, 0), (A::Search, true));
        assert_eq!(enter_action(0x4_0001, 3, 0), (A::Search, true));
        assert_eq!(enter_action(0x2_0001, 3, 0), (A::Search, true));
        assert_eq!(content_type(0x2_0001, 3, 0), (H::empty(), P::Normal));

        // URL / Go, Next, Done, Previous, custom action_id.
        assert_eq!(enter_action(0x11, 2, 0), (A::Go, true));
        assert_eq!(enter_action(0x1, 5, 0), (A::Next, true));
        assert_eq!(enter_action(0x1, 6, 0), (A::Done, true));
        assert_eq!(enter_action(0x1, 7, 0), (A::Previous, true));
        assert_eq!(enter_action(0x1, 0, 42), (A::Done, true));

        // Chat box with Enter-is-send disabled: MULTI_LINE + NO_ENTER_ACTION -> newline.
        assert_eq!(enter_action(0x2_0001, 4 | NO_ENTER, 0), (A::Newline, false));
        assert_eq!(
            content_type(0x2_0001, 4 | NO_ENTER, 0),
            (H::Multiline, P::Normal)
        );
        // Chat box with Enter-is-send enabled: MULTI_LINE + SEND without NO_ENTER_ACTION -> send.
        assert_eq!(enter_action(0x2_0001, 4, 0), (A::Send, true));
        assert_eq!(content_type(0x2_0001, 4, 0), (H::empty(), P::Normal));

        // Single-line editor without action (e.g. terminal) -> ordinary Enter key.
        assert_eq!(enter_action(0x1, 0, 0), (A::Default, false));
        assert_eq!(enter_action(0x1, 1, 0), (A::Default, false));
        assert_eq!(enter_action(0x1, 6 | NO_ENTER, 0), (A::Default, false));
    }

    #[test]
    fn submit_action_is_forwarded_in_done_transaction() {
        let mut input = fixture();
        let editor = editor_with(8, 0, 143, 1);
        input.editor = Some(editor.clone());
        input.enabled = Some(editor);
        input.serial = 3;
        input.edit.perform_action = Some(true);
        input.done(3);
        let edit: serde_json::Value = serde_json::from_slice(&input.outgoing).unwrap();
        assert_eq!(edit["session"], 8);
        assert_eq!(edit["perform_action"], true);
    }
}
