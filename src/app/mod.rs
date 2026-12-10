use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::Context as _;
use itertools::Itertools;
use regex::Regex;
use tokio::sync::mpsc;
use tracing::{debug, error, warn};
use uuid::Uuid;

use crate::config::Config;
use crate::data::{Channel, ChannelId, Message, TypingSet};
use crate::event::Event;
use crate::images::ImageCache;
use crate::input::Input;
use crate::receipt::ReceiptHandler;
use crate::signal::SignalManager;
use crate::storage::{MessageId, Storage};
use crate::util::StatefulList;
use crate::{
    app::channel::ChannelPosition,
    command::{ModeKeybinding, get_keybindings},
};
use crate::{app::window::MessageWindow, channels::SelectChannel};

use presage::proto::data_message::Sticker;

mod channel;
mod input;
mod message;
mod window;

pub struct App {
    pub config: Config,
    signal_manager: Box<dyn SignalManager>,
    pub storage: Box<dyn Storage>,
    /// List of channels in memory
    ///
    /// Additionally used as in-memory cache. All writes to the storage must update the data in this
    /// list.
    pub channels: StatefulList<Channel>,
    pub(crate) positions: BTreeMap<ChannelId, ChannelPosition>,
    pub(crate) window: Option<MessageWindow>,
    pub help_scroll: (u16, u16),
    pub user_id: Uuid,
    pub should_quit: bool,
    pub should_clear: bool,
    pub open_editor_requested: bool,
    display_help: bool,
    show_channel_list: bool,
    receipt_handler: ReceiptHandler,
    pub input: Input,
    drafts: BTreeMap<ChannelId, Input>,
    pub is_multiline_input: bool,
    editing: Option<MessageId>,
    pub(crate) select_channel: SelectChannel,
    clipboard: Option<arboard::Clipboard>,
    event_tx: mpsc::UnboundedSender<Event>,
    // It is expensive to hit the signal manager contacts storage, so we cache it
    names_cache: Cell<Option<BTreeMap<Uuid, String>>>,
    /// Users whose profile name is being resolved via Signal server
    resolving_profile_names: HashSet<Uuid>,
    pub mode_keybindings: ModeKeybinding,
    /// When the current channel was selected (for dwell-based timer activation)
    channel_selected_at: std::time::Instant,
    /// Channel whose message timers have been activated (avoids repeated scanning)
    timers_activated_for: Option<ChannelId>,
    /// Points to the next message that will expire
    next_expiring_at: Option<u64>,
    /// The height of the message view in the renderer
    ///
    /// Written by the renderer, used to load enough messages to fill the view
    pub(crate) message_view_height: usize,
    pub(crate) images: ImageCache,
}

impl App {
    pub fn try_new(
        config: Config,
        signal_manager: Box<dyn SignalManager>,
        storage: Box<dyn Storage>,
    ) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let user_id = signal_manager.user_id();

        // build the list of channels
        let mut channels = StatefulList {
            items: storage.channels(),
            ..Default::default()
        };
        channels.next();

        let clipboard = arboard::Clipboard::new()
            .map_err(|error| warn!(%error, "clipboard disabled"))
            .ok();

        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let mode_keybindings = get_keybindings(&config.keybindings, config.default_keybindings)
            .expect("keybinding configuration failed");

        let next_expiring_at = storage.next_expiring_at();
        let images = ImageCache::new(config.image_height, event_tx.clone());

        let mut app = Self {
            config,
            signal_manager,
            user_id,
            storage,
            channels,
            positions: Default::default(),
            window: None,
            help_scroll: (0, 0),
            should_quit: false,
            should_clear: false,
            open_editor_requested: false,
            display_help: false,
            show_channel_list: true,
            receipt_handler: ReceiptHandler::new(),
            input: Default::default(),
            drafts: BTreeMap::new(),
            is_multiline_input: false,
            editing: None,
            select_channel: Default::default(),
            clipboard,
            event_tx,
            names_cache: Default::default(),
            resolving_profile_names: Default::default(),
            mode_keybindings,
            channel_selected_at: std::time::Instant::now(),
            timers_activated_for: None,
            next_expiring_at,
            message_view_height: 0,
            images,
        };

        app.on_channel_changed();

        Ok((app, event_rx))
    }

    /// Resolve and cache all user names for the known user channels
    pub async fn populate_names_cache(&self) {
        let mut names_cache = BTreeMap::new();
        for user_id in self
            .channels()
            .iter()
            .filter_map(|channel| channel.id.user())
        {
            if let Some(name) = self.resolve_name(user_id).await {
                names_cache.insert(user_id, name);
            }
        }
        let mut cache = self.names_cache.take().unwrap_or_default();
        cache.extend(names_cache);
        self.names_cache.replace(Some(cache));
    }

    pub fn get_input(&mut self) -> &mut Input {
        if self.select_channel.is_shown {
            &mut self.select_channel.input
        } else {
            &mut self.input
        }
    }

    /// Save current input to the old channel's draft and load the new channel's draft.
    pub fn swap_channel_draft(
        &mut self,
        old_channel: Option<ChannelId>,
        new_channel: Option<ChannelId>,
    ) {
        if old_channel == new_channel {
            return;
        }
        // Save current input as old channel's draft
        if let Some(old_id) = old_channel {
            let old_input = std::mem::take(&mut self.input);
            if !old_input.is_empty() {
                self.drafts.insert(old_id, old_input);
            } else {
                self.drafts.remove(&old_id);
            }
        }
        // Restore new channel's draft
        if let Some(new_id) = new_channel {
            self.input = self.drafts.remove(&new_id).unwrap_or_default();
        } else {
            self.input = Input::default();
        }
    }

    pub fn writing_people(&self, channel: &Channel) -> Option<String> {
        if channel.is_writing() {
            let uuids: Box<dyn Iterator<Item = Uuid>> = match &channel.typing {
                TypingSet::GroupTyping(map) => Box::new(map.keys().copied()),
                TypingSet::SingleTyping(Some(_)) => {
                    Box::new(std::iter::once(channel.user_id().unwrap()))
                }
                TypingSet::SingleTyping(None) => Box::new(std::iter::empty()),
            };
            Some(format!(
                "[{}] writing...",
                uuids.map(|id| self.name_by_id_cached(id)).format(", ")
            ))
        } else {
            None
        }
    }

    /// Returns the name of a user by their ID from the cache without resolving it.
    pub fn name_by_id_cached(&self, id: Uuid) -> String {
        if self.user_id == id {
            // it's me
            return self.config.user.display_name.clone();
        };

        let cache = self.names_cache.take().unwrap_or_default();
        let name = cache.get(&id).cloned().unwrap_or_else(|| id.to_string());
        self.names_cache.replace(Some(cache));
        name
    }

    /// Resolves name of a user by their id
    ///
    /// The resolution is done from the following places:
    ///
    /// 1. signal's profile name storage
    /// 2. signal's contacts storage
    /// 3. internal gurk's user name table
    async fn resolve_name(&self, user_id: Uuid) -> Option<String> {
        if let Some(name) = self.signal_manager.profile_name(user_id).await {
            debug!(name, "resolved name as profile name");
            return Some(name);
        }
        if let Some(contact) = self.signal_manager.contact(user_id).await {
            if !contact.name.trim().is_empty() {
                debug!(name = contact.name, "resolved name from contacts");
                return Some(contact.name);
            } else {
                debug!(%user_id, "resolved empty name from contacts, skipping");
            }
        }
        if let Some(name) = self
            .storage
            .name(user_id)
            .filter(|name| !name.trim().is_empty())
        {
            debug!(%name, "resolved name from storage");
            return Some(name);
        }
        None
    }

    // Resolves name of a user by their id
    pub async fn name_by_id(&self, id: Uuid) -> String {
        if self.user_id == id {
            // it's me
            self.config.user.display_name.clone()
        } else {
            self.name_by_id_or_cache(id, |id| self.resolve_name(id))
                .await
        }
    }

    async fn name_by_id_or_cache<F>(&self, id: Uuid, on_miss: impl FnOnce(Uuid) -> F) -> String
    where
        F: Future<Output = Option<String>>,
    {
        let cache = self.names_cache.take().unwrap_or_default();
        let name = cache.get(&id).cloned();
        self.names_cache.replace(Some(cache));

        if let Some(name) = name {
            name
        } else if let Some(name) = on_miss(id).await {
            let mut cache = self.names_cache.take().unwrap_or_default();
            cache.insert(id, name.clone());
            self.names_cache.replace(Some(cache));
            name
        } else {
            id.to_string()
        }
    }

    pub fn channel_name<'a>(&self, channel: &'a Channel) -> Cow<'a, str> {
        if let Some(id) = channel.user_id() {
            self.name_by_id_cached(id).into()
        } else {
            (&channel.name).into()
        }
    }

    pub fn toggle_help(&mut self) {
        self.display_help = !self.display_help;
    }

    pub fn is_help(&self) -> bool {
        self.display_help
    }

    pub fn is_select_channel_shown(&self) -> bool {
        self.select_channel.is_shown
    }

    pub fn is_channel_list_shown(&self) -> bool {
        self.show_channel_list
    }

    pub fn is_images_enabled(&self) -> bool {
        self.images.is_enabled()
    }

    /// Enables inline images with the terminal graphics protocol detected by `picker`
    pub fn set_image_picker(&mut self, picker: ratatui_image::picker::Picker) {
        self.images.set_picker(picker);
    }

    /// Re-encodes inline images on the next draw, e.g. after the terminal was cleared
    pub fn reset_images(&mut self) {
        self.images.clear_encoded();
    }

    /// Escape sequences deleting the images dropped from the cache from the terminal
    pub fn take_image_commands(&mut self) -> String {
        self.images.take_terminal_commands()
    }

    pub fn toggle_channel_list(&mut self) {
        self.show_channel_list = !self.show_channel_list;
    }

    pub fn handle_event(&mut self, event: Event) -> anyhow::Result<()> {
        match event {
            Event::SentTextResult { message_id, result } => {
                if let Err(error) = result {
                    let mut message = self.storage.message(message_id).context("no message")?;
                    message.send_failed = Some(error.to_string());
                    self.store_message(message_id.channel_id, message);
                }
            }
            Event::AttachmentSaved {
                message_id,
                attachment,
            } => {
                self.on_attachment_saved(message_id, attachment);
            }
            Event::ProfileNameResolved { user_id, name } => {
                self.resolving_profile_names.remove(&user_id);
                if let Some(name) = name.filter(|name| !name.is_empty()) {
                    self.on_profile_name_resolved(user_id, name);
                }
            }
            Event::ImageLoaded => {} // redrawn after every event
        }
        Ok(())
    }

    pub(crate) fn is_editing(&self) -> bool {
        self.editing.is_some()
    }
}

#[derive(Debug, Default)]
pub(super) struct HandleReactionOptions {
    pub(super) remove: bool,
    pub(super) notify: bool,
    pub(super) bell: bool,
}

impl HandleReactionOptions {
    pub(super) fn new() -> Self {
        Default::default()
    }

    pub(super) fn remove(self, remove: bool) -> Self {
        Self { remove, ..self }
    }

    pub(super) fn notify(self, notify: bool) -> Self {
        Self { notify, ..self }
    }

    pub(super) fn bell(self, bell: bool) -> Self {
        Self { bell, ..self }
    }
}

/// Returns an emoji string if `s` is an emoji or if `s` is a GitHub emoji shortcode.
pub fn to_emoji(s: &str) -> Option<&str> {
    let s = s.trim();
    if emojis::get(s).is_some() {
        Some(s)
    } else {
        let s = s.strip_prefix(':')?.strip_suffix(':')?;
        Some(emojis::get_by_shortcode(s)?.as_str())
    }
}

pub(super) fn open_url(message: &Message, url_regex: &Regex) -> Option<()> {
    let text = message.message.as_ref()?;
    let m = url_regex.find(text)?;
    let url = m.as_str();
    let result = if let Some(path) = url.strip_prefix("file://") {
        opener::open(Path::new(path))
    } else {
        opener::open(url)
    };
    if let Err(error) = result {
        error!(url, %error, "failed to open");
    }
    Some(())
}

pub(super) fn open_file(message: &Message) -> Option<()> {
    let attachment = message.attachments.first()?;
    let file: &Path = attachment.filename.as_ref();
    if let Err(error) = opener::open(file) {
        let path = file.display().to_string();
        error!(path, %error, "failed to open");
    }
    Some(())
}

pub(super) fn notification_text_for_attachments(num_attachments: usize) -> Option<String> {
    match num_attachments {
        0 => None,
        1 => Some("<attachment>".into()),
        n => Some(format!("<attachments ({n})>")),
    }
}

pub(super) fn add_emoji_from_sticker(body: &mut Option<String>, sticker: Option<Sticker>) {
    if let Some(Sticker { emoji: Some(e), .. }) = sticker {
        *body = Some(format!("<{e}>"));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use chrono::{DateTime, FixedOffset};

    use arboard::ImageData;

    use crate::data::GroupData;
    use crate::signal::GroupMasterKeyBytes;
    use crate::signal::test::SignalManagerMock;
    use crate::{config::User, storage::SqliteStorage};

    use super::*;

    pub(crate) async fn test_app() -> (
        App,
        mpsc::UnboundedReceiver<Event>,
        Rc<RefCell<Vec<Message>>>,
    ) {
        let url = "sqlite::memory:".parse().unwrap();
        let mut storage = SqliteStorage::open_unencrypted(&url).await.unwrap();

        let signal_manager = SignalManagerMock::new();
        let sent_messages = signal_manager.sent_messages.clone();

        let channel_id = ChannelId::User(Uuid::new_v4());
        let channel = Channel {
            id: channel_id,
            name: "test".to_string(),
            group_data: Some(GroupData {
                master_key_bytes: GroupMasterKeyBytes::default(),
                members: vec![signal_manager.user_id()],
                revision: 1,
            }),
            unread_messages: 1,
            muted: false,
            typing: TypingSet::GroupTyping(Default::default()),
            expire_timer: None,
        };
        storage.store_channel(&channel);
        storage.store_message(
            channel_id,
            &Message {
                from_id: signal_manager.user_id(),
                message: Some("First message".to_string()),
                arrived_at: 0,
                quote: Default::default(),
                attachments: Default::default(),
                reactions: Default::default(),
                receipt: Default::default(),
                body_ranges: Default::default(),
                send_failed: Default::default(),
                attachment_downloads: Default::default(),
                edit: Default::default(),
                edited: Default::default(),
                deleted: Default::default(),
                expire_timer: None,
                expires_at: None,
                link_previews: Default::default(),
            },
        );

        let user = User {
            display_name: "Tyler Durden".to_string(),
        };
        let mut config = Config::with_user(user);
        // don't send real desktop notifications from tests
        config.notifications.enabled = false;
        let (mut app, events) =
            App::try_new(config, Box::new(signal_manager), Box::new(storage)).unwrap();
        app.channels.state.select(Some(0));

        (app, events, sent_messages)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_send_input() {
        let (mut app, mut events, sent_messages) = test_app().await;
        let input = "Hello, World!";
        for c in input.chars() {
            app.get_input().put_char(c);
        }
        let channel_id = app.channels().first().unwrap().id;
        app.send_input(channel_id);

        assert_eq!(sent_messages.borrow().len(), 1);
        let msg = sent_messages.borrow()[0].clone();
        assert_eq!(msg.message.as_ref().unwrap(), input);

        let channel = app.channel(channel_id).unwrap();
        assert_eq!(channel.unread_messages, 0);

        assert_eq!(app.get_input().data, "");

        match events.recv().await.unwrap() {
            Event::SentTextResult { message_id, result } => {
                assert_eq!(message_id.arrived_at, msg.arrived_at);
                assert!(result.is_ok());
            }
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_send_input_with_emoji() {
        let (mut app, mut events, sent_messages) = test_app().await;
        let input = "\u{1F47B}";
        for c in input.chars() {
            app.get_input().put_char(c);
        }

        let channel_id = app.channels().first().unwrap().id;
        app.send_input(channel_id);

        assert_eq!(sent_messages.borrow().len(), 1);
        let msg = sent_messages.borrow()[0].clone();
        assert_eq!(msg.message.as_ref().unwrap(), input);

        assert_eq!(app.get_input().data, "");

        match events.recv().await.unwrap() {
            Event::SentTextResult { message_id, result } => {
                assert_eq!(message_id.arrived_at, msg.arrived_at);
                assert!(result.is_ok());
            }
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_send_input_with_emoji_codepoint() {
        let (mut app, mut events, sent_messages) = test_app().await;
        let input = ":thumbsup:";
        for c in input.chars() {
            app.get_input().put_char(c);
        }

        let channel_id = app.channels().first().unwrap().id;
        app.send_input(channel_id);

        assert_eq!(sent_messages.borrow().len(), 1);
        let msg = sent_messages.borrow()[0].clone();
        assert_eq!(msg.message.as_ref().unwrap(), "\u{1F44D}");

        match events.recv().await.unwrap() {
            Event::SentTextResult { message_id, result } => {
                assert_eq!(message_id.arrived_at, msg.arrived_at);
                assert!(result.is_ok());
            }
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_reaction_with_emoji() {
        let (mut app, _events, _sent_messages) = test_app().await;

        let channel_id = app.channels().first().unwrap().id;
        app.positions.entry(channel_id).or_default().selected =
            Some(app.storage.messages_tail(channel_id, 1)[0].arrived_at);

        app.get_input().put_char('\u{1F44D}');

        let channel_id = app.channels().first().unwrap().id;
        app.add_reaction(channel_id, None).await;

        let arrived_at = app.storage.messages_tail(channel_id, 1)[0].arrived_at;
        let reactions = &app
            .storage
            .message(MessageId::new(channel_id, arrived_at))
            .unwrap()
            .reactions;
        assert_eq!(reactions.len(), 1);
        assert_eq!(reactions[0], (app.user_id, "\u{1F44D}".to_string()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_reaction_with_emoji_codepoint() {
        let (mut app, _events, _sent_messages) = test_app().await;

        let channel_id = app.channels().first().unwrap().id;
        app.positions.entry(channel_id).or_default().selected =
            Some(app.storage.messages_tail(channel_id, 1)[0].arrived_at);

        for c in ":thumbsup:".chars() {
            app.get_input().put_char(c);
        }
        app.add_reaction(channel_id, None).await;

        let arrived_at = app.storage.messages_tail(channel_id, 1)[0].arrived_at;
        let reactions = &app
            .storage
            .message(MessageId::new(channel_id, arrived_at))
            .unwrap()
            .reactions;
        assert_eq!(reactions.len(), 1);
        assert_eq!(reactions[0], (app.user_id, "\u{1F44D}".to_string()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_remove_reaction() {
        let (mut app, _events, _sent_messages) = test_app().await;

        let channel_id = app.channels().first().unwrap().id;
        app.positions.entry(channel_id).or_default().selected =
            Some(app.storage.messages_tail(channel_id, 1)[0].arrived_at);

        let arrived_at = app.storage.messages_tail(channel_id, 1)[0].arrived_at;
        let mut message = app
            .storage
            .message(MessageId::new(channel_id, arrived_at))
            .unwrap();
        message
            .reactions
            .push((app.user_id, "\u{1F44D}".to_string()));
        app.store_message(channel_id, message);
        app.add_reaction(channel_id, None).await;

        let reactions = &app
            .storage
            .message(MessageId::new(channel_id, arrived_at))
            .unwrap()
            .reactions;
        assert!(reactions.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_invalid_reaction() {
        let (mut app, _events, _sent_messages) = test_app().await;

        let channel_id = app.channels().first().unwrap().id;
        app.positions.entry(channel_id).or_default().selected =
            Some(app.storage.messages_tail(channel_id, 1)[0].arrived_at);

        for c in ":thumbsup".chars() {
            app.get_input().put_char(c);
        }
        app.add_reaction(channel_id, None).await;

        assert_eq!(app.get_input().data, ":thumbsup");
        let arrived_at = app.storage.messages_tail(channel_id, 1)[0].arrived_at;
        let reactions = &app
            .storage
            .message(MessageId::new(channel_id, arrived_at))
            .unwrap()
            .reactions;
        assert!(reactions.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_handle_reaction_requires_emoji() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let channel_id = app.channels().first().unwrap().id;
        let arrived_at = app.storage.messages_tail(channel_id, 1)[0].arrived_at;
        let sender = Uuid::new_v4();

        for not_emoji in ["", "a", "] fake [", "\u{1F44D}\u{1F44D}"] {
            let handled = app
                .handle_reaction(
                    channel_id,
                    arrived_at,
                    sender,
                    not_emoji.to_string(),
                    HandleReactionOptions::new(),
                )
                .await;
            assert_eq!(handled, None, "{not_emoji:?}");
        }
        let message = app
            .storage
            .message(MessageId::new(channel_id, arrived_at))
            .unwrap();
        assert!(message.reactions.is_empty());

        for emoji in ["\u{1F44D}", "\u{1F44D}\u{1F3FD}", "\u{2764}\u{FE0F}"] {
            app.handle_reaction(
                channel_id,
                arrived_at,
                sender,
                emoji.to_string(),
                HandleReactionOptions::new(),
            )
            .await
            .unwrap();
            let message = app
                .storage
                .message(MessageId::new(channel_id, arrived_at))
                .unwrap();
            assert_eq!(message.reactions, [(sender, emoji.to_string())]);
        }
    }

    #[test]
    fn test_to_emoji() {
        assert_eq!(to_emoji("\u{1F680}"), Some("\u{1F680}"));
        assert_eq!(to_emoji("  \u{1F680}   "), Some("\u{1F680}")); // trimmed
        assert_eq!(to_emoji(":rocket:"), Some("\u{1F680}"));
        assert_eq!(to_emoji("\u{261D}\u{1F3FF}"), Some("\u{261D}\u{1F3FF}"));
        assert_eq!(to_emoji("a"), None);
    }

    #[test]
    fn test_extract_attachments() {
        let tempdir = tempfile::tempdir().unwrap();
        let image_png = tempdir.path().join("image.png");
        let image_jpg = tempdir.path().join("image.jpg");

        std::fs::write(&image_png, b"some png data").unwrap();
        std::fs::write(&image_jpg, b"some jpg data").unwrap();

        let clipboard_image = ImageData {
            width: 1,
            height: 1,
            bytes: vec![0, 0, 0, 0].into(), // RGBA single pixel
        };

        let message = format!(
            "Hello, file://{} file://{} World! file://clip",
            image_png.display(),
            image_jpg.display(),
        );

        let at_str = "2023-01-01T00:00:00+0200";
        let at: DateTime<FixedOffset> = at_str.parse().unwrap();

        let (cleaned_message, specs) =
            App::extract_attachments(&message, at, || Some(Ok(clipboard_image.clone())));
        assert_eq!(cleaned_message, "Hello, World!");
        dbg!(&specs);

        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].0.content_type, "image/png");
        assert_eq!(specs[0].0.file_name, Some("image.png".into()));
        assert_eq!(specs[1].0.content_type, "image/jpeg");
        assert_eq!(specs[1].0.file_name, Some("image.jpg".into()));
        assert_eq!(specs[2].0.content_type, "image/png");
        assert_eq!(
            specs[2].0.file_name,
            Some(format!("screenshot-{at_str}.png"))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_message_does_not_replace_other_authors_message() {
        use presage::libsignal_service::content::{Content, ContentBody, Metadata};
        use presage::libsignal_service::protocol::{DeviceId, ServiceId};
        use presage::proto::DataMessage;

        let (mut app, _events, _sent_messages) = test_app().await;
        let channel_id = app.channels().first().unwrap().id;
        let ChannelId::User(contact) = channel_id else {
            panic!("test channel is a user channel");
        };
        // the fixture's message at 0 is from the user
        let now = chrono::Utc::now();
        let content = Content {
            metadata: Metadata {
                sender: ServiceId::Aci(contact.into()),
                destination: ServiceId::Aci(app.user_id.into()),
                sender_device: DeviceId::new(1).unwrap(),
                pni_verified: None,
                client_timestamp: now,
                server_timestamp: now,
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
            body: ContentBody::DataMessage(DataMessage {
                body: Some("replaced".to_string()),
                timestamp: Some(0),
                profile_key: Some(vec![0; 32]),
                ..Default::default()
            }),
        };

        app.on_message(Box::new(content)).await.unwrap();

        let message = app.storage.message(MessageId::new(channel_id, 0)).unwrap();
        assert_eq!(message.from_id, app.user_id);
        assert_eq!(message.message.as_deref(), Some("First message"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ensure_user_is_known_resolves_in_background() {
        let (mut app, mut events, _sent_messages) = test_app().await;
        let uuid = Uuid::new_v4();

        app.ensure_user_is_known(uuid, Some([0; 32])).await;
        assert_eq!(app.storage.name(uuid), Some(uuid.to_string()));
        let name = app.name_by_id(uuid).await;
        let channel_id = app.ensure_contact_channel_exists(uuid, &name).await;

        match events.recv().await.unwrap() {
            Event::ProfileNameResolved { user_id, name } => {
                assert_eq!(user_id, uuid);
                assert_eq!(name, None);
            }
            event => panic!("unexpected event: {event:?}"),
        }

        app.on_profile_name_resolved(uuid, "ellie".to_string());
        assert_eq!(app.storage.name(uuid).as_deref(), Some("ellie"));
        assert_eq!(app.name_by_id(uuid).await, "ellie");
        assert_eq!(app.channel(channel_id).unwrap().name, "ellie");
    }

    mod expire_timer {
        use presage::libsignal_service::content::{Content, ContentBody, Metadata};
        use presage::libsignal_service::protocol::{DeviceId, ServiceId};
        use presage::proto::{DataMessage, GroupContextV2};

        use super::*;

        const MASTER_KEY: GroupMasterKeyBytes = [7; 32];

        fn content_from(sender: Uuid, data_message: DataMessage) -> Box<Content> {
            let now = chrono::Utc::now();
            Box::new(Content {
                metadata: Metadata {
                    sender: ServiceId::Aci(sender.into()),
                    destination: ServiceId::Aci(Uuid::nil().into()),
                    sender_device: DeviceId::new(1).unwrap(),
                    pni_verified: None,
                    client_timestamp: now,
                    server_timestamp: now,
                    needs_receipt: false,
                    unidentified_sender: false,
                    was_plaintext: false,
                    server_guid: None,
                },
                body: ContentBody::DataMessage(data_message),
            })
        }

        fn group_message(revision: u32, expire_timer: Option<u32>) -> DataMessage {
            DataMessage {
                body: Some("hi".to_string()),
                timestamp: Some(1000),
                expire_timer,
                group_v2: Some(GroupContextV2 {
                    master_key: Some(MASTER_KEY.to_vec()),
                    revision: Some(revision),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        fn add_group(app: &mut App, member: Uuid, revision: u32) -> ChannelId {
            let channel_id = ChannelId::from_master_key_bytes(MASTER_KEY).unwrap();
            let members = vec![app.user_id, member];
            app.store_channel(Channel {
                id: channel_id,
                name: "group".to_string(),
                group_data: Some(GroupData {
                    master_key_bytes: MASTER_KEY,
                    members,
                    revision,
                }),
                unread_messages: 0,
                muted: false,
                typing: TypingSet::GroupTyping(Default::default()),
                expire_timer: Some(3600),
            });
            channel_id
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_group_message_does_not_change_expire_timer() {
            let (mut app, _events, _sent_messages) = test_app().await;
            let member = Uuid::new_v4();
            // same revision as returned by SignalManagerMock::resolve_group: not refreshed
            let channel_id = add_group(&mut app, member, 0);

            app.on_message(content_from(member, group_message(0, None)))
                .await
                .unwrap();
            assert_eq!(app.channel(channel_id).unwrap().expire_timer, Some(3600));

            app.on_message(content_from(member, group_message(0, Some(5))))
                .await
                .unwrap();
            assert_eq!(app.channel(channel_id).unwrap().expire_timer, Some(3600));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_group_expire_timer_follows_group_state() {
            let (mut app, _events, _sent_messages) = test_app().await;
            let member = Uuid::new_v4();
            // stale revision: refreshed from the group state, which has no timer in the mock
            let channel_id = add_group(&mut app, member, 1);

            app.on_message(content_from(member, group_message(0, Some(3600))))
                .await
                .unwrap();
            assert_eq!(app.channel(channel_id).unwrap().expire_timer, None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_direct_message_changes_expire_timer() {
            let (mut app, _events, _sent_messages) = test_app().await;
            let channel_id = app.channels().first().unwrap().id;
            let ChannelId::User(contact) = channel_id else {
                panic!("test channel is a user channel");
            };

            let message = DataMessage {
                body: Some("hi".to_string()),
                timestamp: Some(1000),
                expire_timer: Some(60),
                profile_key: Some(vec![0; 32]),
                ..Default::default()
            };
            app.on_message(content_from(contact, message))
                .await
                .unwrap();
            assert_eq!(app.channel(channel_id).unwrap().expire_timer, Some(60));
        }
    }
}
