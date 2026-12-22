use ratatui::widgets::ListState;
use uuid::Uuid;

use crate::data::ChannelId;
use crate::input::Input;
use crate::storage::Storage;

#[derive(Default)]
pub(crate) enum RecipientLookup {
    #[default]
    Idle,
    Pending(std::pin::Pin<Box<dyn Future<Output = anyhow::Result<Option<Uuid>>>>>),
    Invalid,
    NotFound,
    Failed,
}

#[derive(Default)]
pub(crate) struct SelectChannel {
    pub is_shown: bool,
    pub lookup: RecipientLookup,
    pub input: Input,
    pub state: ListState,
    items: Vec<ItemData>,
    filtered_index: Vec<usize>,
    filtered_input: Option<String>,
}

pub(crate) struct ItemData {
    channel_id: ChannelId,
    pub name: String,
    last_message_at: Option<u64>,
}

impl ItemData {
    pub fn is_contact_without_messages(&self) -> bool {
        matches!(self.channel_id, ChannelId::User(_)) && self.last_message_at.is_none()
    }
}

impl SelectChannel {
    pub fn is_phone_query(&self) -> bool {
        cfg!(feature = "phone-lookup") && self.input.data.trim_start().starts_with('+')
    }

    pub fn is_lookup(&self) -> bool {
        self.input.data.starts_with('@') || self.is_phone_query()
    }

    pub fn reset(&mut self, storage: &dyn Storage) {
        self.input.take();
        self.state = Default::default();

        let items = storage.channels().into_iter().map(|channel| ItemData {
            channel_id: channel.id,
            name: channel.name,
            last_message_at: storage
                .last_message(channel.id)
                .map(|message| message.arrived_at),
        });
        self.filtered_input = None;
        self.items.clear();
        self.items.extend(items);
        self.items.sort_by(|a, b| {
            b.last_message_at
                .cmp(&a.last_message_at)
                .then_with(|| a.name.cmp(&b.name))
        });

        self.filtered_index.clear();
    }

    pub fn prev(&mut self) {
        self.filter_by_input();
        if let Some(idx) = self.state.selected() {
            self.state.select(Some(idx.saturating_sub(1)));
        }
    }

    pub fn next(&mut self) {
        self.filter_by_input();
        if let Some(idx) = self.state.selected()
            && idx + 1 < self.filtered_index.len()
        {
            self.state.select(Some(idx + 1));
        }
    }

    // Navigation and Enter can arrive before the next draw.
    fn filter_by_input(&mut self) {
        if self.filtered_input.as_ref() != Some(&self.input.data) {
            let query = self.input.data.to_lowercase();
            self.filtered_index.clear();
            self.filtered_index
                .extend(self.items.iter().enumerate().filter_map(|(idx, item)| {
                    (query.is_empty() || item.name.to_lowercase().contains(&query)).then_some(idx)
                }));
            self.filtered_input = Some(self.input.data.clone());
            self.state = ListState::default();
        }
        if self.state.selected().is_none() && !self.filtered_index.is_empty() {
            self.state.select(Some(0));
        }
    }

    pub fn filtered_items(&mut self) -> impl Iterator<Item = &ItemData> {
        self.filter_by_input();
        self.filtered_index.iter().map(|&idx| &self.items[idx])
    }

    pub fn selected_channel_id(&mut self) -> Option<&ChannelId> {
        self.filter_by_input();
        let idx = self.state.selected()?;
        let item_idx = *self.filtered_index.get(idx)?;
        let item = &self.items[item_idx];
        Some(&item.channel_id)
    }
}
