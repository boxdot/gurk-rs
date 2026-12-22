use tracing::{debug, error};
use uuid::Uuid;

use crate::data::{Channel, ChannelId, GroupData, TypingSet};
use crate::signal::SignalManager;

use super::Storage;

/// Import named contacts, replace placeholder names and update group channels.
pub async fn sync_from_signal(manager: &dyn SignalManager, storage: &mut dyn Storage) {
    for contact in manager.contacts().await {
        let existing = storage.channel(contact.uuid.into());
        if let Some(channel) = Channel::synced_contact(&contact, existing.as_ref()) {
            storage.store_channel(&channel);
        }
    }

    for (master_key_bytes, group) in manager.groups().await {
        let channel_id = match ChannelId::from_master_key_bytes(master_key_bytes) {
            Ok(channel_id) => channel_id,
            Err(error) => {
                error!(%error, "failed to derive group id from master key bytes");
                continue;
            }
        };
        let new_group_data = || GroupData {
            master_key_bytes,
            members: group
                .members
                .iter()
                .map(|member| member.aci.into())
                .collect(),
            revision: group.revision,
        };
        match storage.channel(channel_id) {
            Some(mut channel) => {
                let mut is_changed = false;
                if channel.name != group.title {
                    channel.name = group.title;
                    is_changed = true;
                }
                if channel.group_data.as_ref().map(|d| d.revision) != Some(group.revision) {
                    let group_data = channel.group_data.get_or_insert_with(new_group_data);
                    group_data.revision = group.revision;
                    is_changed = true;
                }
                if channel
                    .group_data
                    .as_ref()
                    .map(|d| d.members.iter().copied())
                    .into_iter()
                    .flatten()
                    .ne(group.members.iter().map(|m| Uuid::from(m.aci)))
                {
                    let group_data = channel.group_data.get_or_insert_with(new_group_data);
                    group_data.members = group.members.iter().map(|m| m.aci.into()).collect();
                    is_changed = true;
                }
                if is_changed {
                    debug!(?channel_id, "storing modified channel from signal manager");
                    storage.store_channel(&channel);
                }
            }
            None => {
                debug!(?channel_id, "storing new channel from signal manager");
                storage.store_channel(&Channel {
                    id: channel_id,
                    name: group.title,
                    group_data: Some(new_group_data()),
                    unread_messages: 0,
                    muted: false,
                    typing: TypingSet::new(true),
                    expire_timer: None,
                });
            }
        }
    }
}
