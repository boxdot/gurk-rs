use std::borrow::Cow;
use std::cmp::Reverse;
use std::time::Instant;

use anyhow::{Context as _, anyhow};
use itertools::Itertools;
use presage::libsignal_service::content::{Content, ContentBody, Metadata};
use presage::libsignal_service::protocol::ServiceId;
use presage::proto::sync_message::{Content as SyncContent, Read, Sent};
use presage::proto::{
    AttachmentPointer, DataMessage, EditMessage, ReceiptMessage, SyncMessage, TypingMessage,
};
use presage::proto::{GroupContextV2, data_message::Delete, data_message::Reaction};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::data::{
    AttachmentDownloads, BodyRange, ChannelId, LinkPreview, Message, TypingAction, TypingSet,
    parse_uuid,
};
use crate::event::Event;
use crate::receipt::{Receipt, ReceiptEvent};
use crate::signal::{Attachment, GroupIdentifierBytes};
use crate::storage::MessageId;

use super::{
    App, HandleReactionOptions, add_emoji_from_sticker, notification_text_for_attachments,
};

impl App {
    /// Stores the `message` in the storage and updates the message window if the channel matches.
    ///
    /// Returns `false` if the message was dropped, e.g. because its timestamp does not fit into an
    /// `i64` or another author's message has the same timestamp.
    pub(crate) fn store_message(&mut self, channel_id: ChannelId, message: Message) -> bool {
        if i64::try_from(message.arrived_at).is_err() {
            warn!(
                message.arrived_at,
                "dropping message with out-of-range timestamp"
            );
            return false;
        }
        if !self.storage.store_message(channel_id, &message) {
            warn!(message.arrived_at, "dropping message: not stored");
            return false;
        }
        if let Some(window) = self.window.as_mut()
            && window.channel_id() == channel_id
        {
            window.upsert(message);
        }
        true
    }

    /// Applies an edit to a stored message and updates the message window with the edited
    /// original.
    ///
    /// Returns `None` if the message pointed to by `target_sent_timestamp` does not exist.
    pub(crate) fn store_edited_message(
        &mut self,
        channel_id: ChannelId,
        target_sent_timestamp: u64,
        message: Message,
    ) -> Option<()> {
        let message =
            self.storage
                .store_edited_message(channel_id, target_sent_timestamp, message)?;
        if let Some(window) = self.window.as_mut()
            && window.channel_id() == channel_id
        {
            window.upsert(message);
        }
        Some(())
    }

    pub async fn on_message(&mut self, content: Box<Content>) -> anyhow::Result<()> {
        // tracing::info!(?content, "incoming");

        #[cfg(feature = "dev")]
        if self.config.developer.dump_raw_messages
            && let Err(e) = crate::dev::dump_raw_message(&content)
        {
            warn!(error = %e, "failed to dump raw message");
        }

        let user_id = self.user_id;

        if let ContentBody::SynchronizeMessage(SyncMessage { ref read, .. }) = content.body {
            self.handle_read(read);
        }

        let (channel_id, message, attachment_pointers) = match (content.metadata, content.body) {
            // Sync delete: we deleted a message from another device (any channel type)
            (
                _,
                ContentBody::SynchronizeMessage(
                    sync_message @ SyncMessage {
                        content:
                            Some(SyncContent::Sent(Sent {
                                message:
                                    Some(DataMessage {
                                        delete:
                                            Some(Delete {
                                                target_sent_timestamp: Some(target_sent_timestamp),
                                            }),
                                        ..
                                    }),
                                ..
                            })),
                        ..
                    },
                ),
            ) => {
                if let Some(channel_id) = sync_message.channel_id() {
                    let message_id = MessageId::new(channel_id, target_sent_timestamp);
                    self.storage.delete_message(message_id);
                    info!(target_sent_timestamp, "message deleted via sync");
                } else {
                    warn!(
                        target_sent_timestamp,
                        "received sync delete for unknown channel"
                    );
                }
                return Ok(());
            }
            // Delete for me: message removed from our own devices only
            (
                _,
                ContentBody::SynchronizeMessage(SyncMessage {
                    content: Some(SyncContent::DeleteForMe(delete_for_me)),
                    ..
                }),
            ) => {
                for msg_delete in &delete_for_me.message_deletes {
                    let channel_id = msg_delete
                        .conversation
                        .as_ref()
                        .and_then(conversation_to_channel_id);
                    let Some(channel_id) = channel_id else {
                        debug!("skipping delete-for-me with unresolvable conversation");
                        continue;
                    };
                    for msg in &msg_delete.messages {
                        if let Some(ts) = msg.sent_timestamp {
                            let message_id = MessageId::new(channel_id, ts);
                            self.storage.remove_message(message_id);
                            self.remove_message_from_view(channel_id, ts);
                            info!(sent_timestamp = ts, "message removed via delete-for-me");
                        }
                    }
                }
                return Ok(());
            }
            // Private note message
            (
                _,
                ContentBody::SynchronizeMessage(SyncMessage {
                    content:
                        Some(SyncContent::Sent(Sent {
                            destination_service_id: ref dest_str,
                            destination_service_id_binary: ref dest_binary,
                            timestamp: Some(timestamp),
                            message:
                                Some(DataMessage {
                                    mut body,
                                    quote,
                                    attachments: attachment_pointers,
                                    sticker,
                                    body_ranges,
                                    reaction: None,
                                    expire_timer,
                                    preview,
                                    ..
                                }),
                            ..
                        })),
                    ..
                }),
            ) if parse_uuid(dest_str.as_deref(), dest_binary.as_deref()) == Some(user_id) => {
                let channel_id = self.ensure_own_channel_exists();
                self.update_channel_expire_timer(channel_id, expire_timer);

                add_emoji_from_sticker(&mut body, sticker);

                let quote = quote.and_then(Message::from_quote).map(Box::new);
                let body_ranges = body_ranges.into_iter().filter_map(BodyRange::from_proto);
                let link_previews = preview.iter().map(LinkPreview::from_proto).collect();

                let message = Message {
                    quote,
                    expire_timer,
                    attachment_downloads: AttachmentDownloads::pending(attachment_pointers.len()),
                    link_previews,
                    ..Message::new(user_id, body, body_ranges, timestamp, Vec::new())
                };
                (channel_id, message, attachment_pointers)
            }
            // reactions
            (
                Metadata { sender, .. },
                ContentBody::SynchronizeMessage(SyncMessage {
                    content:
                        Some(SyncContent::Sent(Sent {
                            destination_service_id: ref dest_str,
                            destination_service_id_binary: ref dest_binary,
                            message:
                                Some(DataMessage {
                                    body: None,
                                    group_v2,
                                    reaction:
                                        Some(Reaction {
                                            emoji: Some(emoji),
                                            remove,
                                            target_author_aci: ref target_author_aci_str,
                                            ref target_author_aci_binary,
                                            target_sent_timestamp: Some(target_sent_timestamp),
                                            ..
                                        }),
                                    ..
                                }),
                            ..
                        })),
                    read,
                    ..
                }),
            ) => {
                let channel_id = if let Some(GroupContextV2 {
                    master_key: Some(master_key),
                    ..
                }) = group_v2
                {
                    ChannelId::from_master_key_bytes(master_key)?
                } else if let Some(uuid) = parse_uuid(dest_str.as_deref(), dest_binary.as_deref()) {
                    ChannelId::User(uuid)
                } else {
                    let uuid = parse_uuid(
                        target_author_aci_str.as_deref(),
                        target_author_aci_binary.as_deref(),
                    )
                    .context("missing target author ACI in sync reaction")?;
                    ChannelId::User(uuid)
                };

                let channel_muted = self
                    .storage
                    .channel(channel_id)
                    .map(|c| c.muted)
                    .unwrap_or(false);
                self.handle_reaction(
                    channel_id,
                    target_sent_timestamp,
                    sender.raw_uuid(),
                    emoji,
                    HandleReactionOptions::new()
                        .remove(remove.unwrap_or(false))
                        .notify(self.config.notifications.show_reactions && !channel_muted)
                        .bell(!self.config.notifications.mute_reactions_bell && !channel_muted),
                )
                .await;
                read.into_iter().for_each(|r| {
                    let Some(timestamp) = r.timestamp else {
                        return;
                    };
                    self.handle_receipt(
                        r.parse_sender_aci().map(Into::into).unwrap_or_default(),
                        Receipt::Read,
                        vec![timestamp],
                    );
                });
                return Ok(());
            }
            (
                Metadata { sender, .. },
                ContentBody::DataMessage(DataMessage {
                    body: None,
                    group_v2,
                    reaction:
                        Some(Reaction {
                            emoji: Some(emoji),
                            remove,
                            target_sent_timestamp: Some(target_sent_timestamp),
                            target_author_aci: ref target_author_aci_str,
                            ref target_author_aci_binary,
                            ..
                        }),
                    ..
                }),
            ) => {
                let channel_id = if let Some(GroupContextV2 {
                    master_key: Some(master_key),
                    revision,
                    ..
                }) = group_v2
                {
                    let channel_id = match revision {
                        Some(revision) => {
                            let master_key = master_key
                                .try_into()
                                .map_err(|_| anyhow!("invalid group master key"))?;
                            self.ensure_group_channel_exists(master_key, revision)
                                .await
                                .context("failed to create group channel")?
                        }
                        None => ChannelId::from_master_key_bytes(master_key)?,
                    };
                    self.ensure_group_member(channel_id, sender.raw_uuid())?;
                    channel_id
                } else if sender.raw_uuid() == self.user_id {
                    // reaction from us => target author is the user channel
                    let uuid = parse_uuid(
                        target_author_aci_str.as_deref(),
                        target_author_aci_binary.as_deref(),
                    )
                    .context("missing target author ACI in reaction")?;
                    ChannelId::User(uuid)
                } else {
                    // reaction is from somebody else => they are the user channel
                    ChannelId::User(sender.raw_uuid())
                };

                let channel_muted = self
                    .storage
                    .channel(channel_id)
                    .map(|c| c.muted)
                    .unwrap_or(false);
                self.handle_reaction(
                    channel_id,
                    target_sent_timestamp,
                    sender.raw_uuid(),
                    emoji,
                    HandleReactionOptions::new()
                        .remove(remove.unwrap_or(false))
                        .notify(self.config.notifications.show_reactions && !channel_muted)
                        .bell(!self.config.notifications.mute_reactions_bell && !channel_muted),
                )
                .await;
                return Ok(());
            }
            // Direct/group message by us from a different device
            (
                Metadata { sender, .. },
                ContentBody::SynchronizeMessage(SyncMessage {
                    content:
                        Some(SyncContent::Sent(Sent {
                            destination_service_id: ref dest_str,
                            destination_service_id_binary: ref dest_binary,
                            timestamp: Some(timestamp),
                            message:
                                Some(DataMessage {
                                    mut body,
                                    profile_key,
                                    group_v2,
                                    quote,
                                    attachments: attachment_pointers,
                                    sticker,
                                    body_ranges,
                                    reaction: None,
                                    expire_timer,
                                    preview,
                                    ..
                                }),
                            ..
                        })),
                    ..
                }),
            ) if sender.raw_uuid() == user_id => {
                let channel_id = if let Some(GroupContextV2 {
                    master_key: Some(master_key),
                    revision: Some(revision),
                    ..
                }) = group_v2
                {
                    // message to a group
                    let master_key = master_key
                        .try_into()
                        .map_err(|_| anyhow!("invalid master key"))?;
                    self.ensure_group_channel_exists(master_key, revision)
                        .await
                        .context("failed to create group channel")?
                } else if let Some(destination_uuid) =
                    parse_uuid(dest_str.as_deref(), dest_binary.as_deref())
                {
                    let profile_key = profile_key
                        .context("sync message with destination without profile key")?
                        .try_into()
                        .map_err(|_| anyhow!("invalid profile key"))?;
                    let name = self.name_by_id(destination_uuid).await;
                    self.ensure_user_is_known(destination_uuid, Some(profile_key))
                        .await;
                    self.ensure_contact_channel_exists(destination_uuid, &name)
                        .await
                } else {
                    debug!("dropping a sync message not attached to a channel");
                    return Ok(());
                };

                add_emoji_from_sticker(&mut body, sticker);

                // Update channel's expire timer if it changed
                self.update_channel_expire_timer(channel_id, expire_timer);

                let quote = quote.and_then(Message::from_quote).map(Box::new);
                let body_ranges = body_ranges.into_iter().filter_map(BodyRange::from_proto);
                let link_previews = preview.iter().map(LinkPreview::from_proto).collect();

                let message = Message {
                    quote,
                    expire_timer,
                    attachment_downloads: AttachmentDownloads::pending(attachment_pointers.len()),
                    link_previews,
                    ..Message::new(user_id, body, body_ranges, timestamp, Vec::new())
                };

                if message.is_empty() {
                    debug!("dropping empty message");
                    return Ok(());
                }

                (channel_id, message, attachment_pointers)
            }
            // Incoming remote delete (delete for everyone)
            (
                Metadata { sender, .. },
                ContentBody::DataMessage(DataMessage {
                    delete:
                        Some(Delete {
                            target_sent_timestamp: Some(target_sent_timestamp),
                        }),
                    group_v2,
                    ..
                }),
            ) => {
                let channel_id = if let Some(GroupContextV2 {
                    master_key: Some(master_key),
                    revision: Some(revision),
                    ..
                }) = group_v2
                {
                    let master_key = master_key
                        .try_into()
                        .map_err(|_| anyhow!("invalid group master key"))?;
                    let channel_id = self
                        .ensure_group_channel_exists(master_key, revision)
                        .await
                        .context("failed to create group channel")?;
                    self.ensure_group_member(channel_id, sender.raw_uuid())?;
                    channel_id
                } else {
                    let name = self.name_by_id(sender.raw_uuid()).await;
                    self.ensure_contact_channel_exists(sender.raw_uuid(), &name)
                        .await
                };

                let message_id = MessageId::new(channel_id, target_sent_timestamp);
                match self.storage.message(message_id) {
                    Some(message) if message.from_id == sender.raw_uuid() => {
                        self.storage.delete_message(message_id);
                        info!(target_sent_timestamp, "message deleted remotely");
                    }
                    Some(_) => {
                        warn!(
                            target_sent_timestamp,
                            "ignoring remote delete of a message from another author"
                        );
                    }
                    None => {
                        warn!(
                            target_sent_timestamp,
                            "received remote delete for unknown message"
                        );
                    }
                }
                return Ok(());
            }
            // Incoming direct/group message
            (
                Metadata { sender, .. },
                ContentBody::DataMessage(DataMessage {
                    mut body,
                    group_v2,
                    timestamp: Some(timestamp),
                    profile_key,
                    quote,
                    attachments: attachment_pointers,
                    sticker,
                    body_ranges,
                    expire_timer,
                    preview,
                    ..
                }),
            ) => {
                let (channel_id, from, channel_muted) = if let Some(GroupContextV2 {
                    master_key: Some(master_key),
                    revision: Some(revision),
                    ..
                }) = group_v2
                {
                    // incoming group message
                    // profile_key can be None and is not required for known contacts
                    let profile_key = match profile_key {
                        Some(profile_key) => Some(
                            profile_key
                                .try_into()
                                .map_err(|_| anyhow!("invalid profile key"))?,
                        ),
                        None => None,
                    };
                    let master_key = master_key
                        .try_into()
                        .map_err(|_| anyhow!("invalid group master key"))?;
                    let channel_id = self
                        .ensure_group_channel_exists(master_key, revision)
                        .await
                        .context("failed to create group channel")?;
                    self.ensure_group_member(channel_id, sender.raw_uuid())?;

                    self.ensure_user_is_known(sender.raw_uuid(), profile_key)
                        .await;
                    let from = self.name_by_id(sender.raw_uuid()).await;
                    let channel = self.channel(channel_id).expect("non-existent channel");
                    (channel_id, from, channel.muted)
                } else {
                    // incoming direct message
                    let profile_key = profile_key
                        .context("sync message with destination without profile key")?
                        .try_into()
                        .map_err(|_| anyhow!("invalid profile key"))?;
                    self.ensure_user_is_known(sender.raw_uuid(), Some(profile_key))
                        .await;
                    let name = self.name_by_id(sender.raw_uuid()).await;
                    let channel_id = self
                        .ensure_contact_channel_exists(sender.raw_uuid(), &name)
                        .await;
                    // Reset typing notification as the Tipyng::Stop are not always sent by the server when a message is sent.
                    let (from, channel_muted) = {
                        let channel = self.channel(channel_id).expect("non-existent channel");
                        (channel.name.clone(), channel.muted)
                    };
                    self.channels
                        .modify_channel_by_id(&mut *self.storage, channel_id, |channel| {
                            channel.reset_writing(sender.raw_uuid())
                        });
                    (channel_id, from, channel_muted)
                };

                add_emoji_from_sticker(&mut body, sticker);

                // Update channel's expire timer if it changed
                self.update_channel_expire_timer(channel_id, expire_timer);

                if !channel_muted {
                    self.notify_about_message(&from, body.as_deref(), attachment_pointers.len());
                }

                // Send "Delivered" receipt
                self.add_receipt_event(ReceiptEvent::new(
                    sender.raw_uuid(),
                    timestamp,
                    Receipt::Delivered,
                ));

                let quote = quote.and_then(Message::from_quote).map(Box::new);
                let body_ranges = body_ranges.into_iter().filter_map(BodyRange::from_proto);
                let link_previews = preview.iter().map(LinkPreview::from_proto).collect();
                let message = Message {
                    quote,
                    expire_timer,
                    attachment_downloads: AttachmentDownloads::pending(attachment_pointers.len()),
                    link_previews,
                    ..Message::new(sender.raw_uuid(), body, body_ranges, timestamp, Vec::new())
                };

                if message.is_empty() {
                    return Ok(());
                }

                (channel_id, message, attachment_pointers)
            }
            (metadata, ContentBody::SynchronizeMessage(sync_message)) => {
                return self.handle_sync_message(metadata, sync_message);
            }
            (
                Metadata { sender, .. },
                ContentBody::ReceiptMessage(ReceiptMessage {
                    r#type: Some(receipt_type),
                    timestamp: timestamps,
                }),
            ) => {
                let receipt = Receipt::from_i32(receipt_type);
                self.handle_receipt(sender.raw_uuid(), receipt, timestamps);
                return Ok(());
            }

            (
                Metadata { sender, .. },
                ContentBody::TypingMessage(TypingMessage {
                    timestamp: Some(timest),
                    group_id,
                    action: Some(act),
                }),
            ) => {
                let group_id_bytes = match group_id.map(TryInto::try_into).transpose() {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        error!("invalid group id: failed to convert to group identified bytes");
                        return Ok(());
                    }
                };
                if self
                    .handle_typing(
                        sender.raw_uuid(),
                        group_id_bytes,
                        TypingAction::from_i32(act),
                        timest,
                    )
                    .is_err()
                {
                    error!("failed to handle typing: unknown error");
                }
                return Ok(());
            }

            // Incoming edit from another user
            (
                Metadata { sender, .. },
                ContentBody::EditMessage(EditMessage {
                    target_sent_timestamp: Some(target_sent_timestamp),
                    data_message:
                        Some(DataMessage {
                            mut body,
                            group_v2,
                            timestamp: Some(timestamp),
                            profile_key,
                            body_ranges,
                            sticker,
                            ..
                        }),
                }),
            ) => {
                let channel_id = if let Some(GroupContextV2 {
                    master_key: Some(master_key),
                    revision: Some(revision),
                    ..
                }) = group_v2
                {
                    let profile_key = match profile_key {
                        Some(pk) => {
                            Some(pk.try_into().map_err(|_| anyhow!("invalid profile key"))?)
                        }
                        None => None,
                    };
                    let master_key = master_key
                        .try_into()
                        .map_err(|_| anyhow!("invalid group master key"))?;
                    let channel_id = self
                        .ensure_group_channel_exists(master_key, revision)
                        .await
                        .context("failed to create group channel")?;
                    self.ensure_group_member(channel_id, sender.raw_uuid())?;
                    self.ensure_user_is_known(sender.raw_uuid(), profile_key)
                        .await;
                    channel_id
                } else {
                    let profile_key = profile_key.and_then(|pk| pk.try_into().ok());
                    self.ensure_user_is_known(sender.raw_uuid(), profile_key)
                        .await;
                    let name = self.name_by_id(sender.raw_uuid()).await;
                    self.ensure_contact_channel_exists(sender.raw_uuid(), &name)
                        .await
                };

                add_emoji_from_sticker(&mut body, sticker);
                let body_ranges = body_ranges.into_iter().filter_map(BodyRange::from_proto);
                let message = Message::new(sender.raw_uuid(), body, body_ranges, timestamp, vec![]);

                if self
                    .store_edited_message(channel_id, target_sent_timestamp, message)
                    .is_some()
                {
                    self.touch_channel(channel_id, sender.raw_uuid() == self.user_id);
                } else {
                    warn!(
                        target_sent_timestamp,
                        "could not find original message from the sender to apply edit"
                    );
                }
                return Ok(());
            }

            unhandled => {
                info!(?unhandled, "skipping unhandled message");
                return Ok(());
            }
        };

        let message_id = MessageId::new(channel_id, message.arrived_at);
        if !self.add_message_to_channel(channel_id, message) {
            return Ok(());
        }
        if !attachment_pointers.is_empty() {
            self.save_attachments(message_id, attachment_pointers);
        }

        Ok(())
    }

    /// Downloads attachments in the background and adds each one to the message when done.
    fn save_attachments(&self, message_id: MessageId, attachment_pointers: Vec<AttachmentPointer>) {
        for attachment_pointer in attachment_pointers {
            let response = self.signal_manager.save_attachment(attachment_pointer);
            let tx = self.event_tx.clone();
            tokio::spawn(async move {
                let attachment = response
                    .await
                    .unwrap_or_else(|_| Err(anyhow!("response for saving attachment was lost")));
                let _ = tx.send(Event::AttachmentSaved {
                    message_id,
                    attachment,
                });
            });
        }
    }

    pub(super) fn on_attachment_saved(
        &mut self,
        message_id: MessageId,
        attachment: anyhow::Result<Attachment>,
    ) {
        let Some(mut message) = self.storage.message(message_id) else {
            debug!(?message_id, "dropping attachment of a removed message");
            return;
        };
        if message.deleted {
            return;
        }
        // download state is not persisted, only kept in the window
        if let Some(window) = self.window.as_ref()
            && window.channel_id() == message_id.channel_id
            && let Some(window_message) = window.get(message_id.arrived_at)
        {
            message.attachment_downloads = window_message.attachment_downloads;
        }
        let downloads = &mut message.attachment_downloads;
        downloads.pending = downloads.pending.saturating_sub(1);
        match attachment {
            Ok(attachment) => message.attachments.push(attachment),
            Err(error) => {
                error!(?message_id, %error, "failed to save attachment");
                downloads.failed += 1;
            }
        }
        self.store_message(message_id.channel_id, message);
    }

    fn notify_about_message(&mut self, from: &str, body: Option<&str>, num_attachments: usize) {
        let attachments_text = notification_text_for_attachments(num_attachments);
        let notification = [body, attachments_text.as_deref()]
            .into_iter()
            .flatten()
            .join(" ");
        if !notification.is_empty() {
            self.notify(from, &notification);
        }
        self.bell();
    }

    fn update_channel_expire_timer(&mut self, channel_id: ChannelId, expire_timer: Option<u32>) {
        if let ChannelId::Group(_) = channel_id {
            // the timer of a group is part of the group state (see ensure_group_channel_exists);
            // the timer in a group message is not authoritative
            return;
        }
        let new_timer = expire_timer.filter(|&t| t > 0);
        self.channels
            .modify_channel_by_id(&mut *self.storage, channel_id, |channel| {
                if channel.expire_timer != new_timer {
                    channel.expire_timer = new_timer;
                    true
                } else {
                    false
                }
            });
    }

    pub fn step_receipts(&mut self) {
        self.receipt_handler.step(self.signal_manager.as_ref());
    }

    /// Expire typing indicators older than TYPING_TIMEOUT_SECS
    pub fn expire_typing_indicators(&mut self) {
        // Can't iterate through channels and update them at the same time
        let writing: Vec<ChannelId> = self
            .channels()
            .iter()
            .filter(|channel| channel.is_writing())
            .map(|channel| channel.id)
            .collect();
        for channel_id in writing {
            self.channels
                .modify_channel_by_id(&mut *self.storage, channel_id, |channel| {
                    channel.expire_typing()
                });
        }
    }

    fn handle_typing(
        &mut self,
        sender_uuid: Uuid,
        group_id: Option<GroupIdentifierBytes>,
        action: TypingAction,
        _timestamp: u64,
    ) -> Result<(), ()> {
        if let Some(gid) = group_id {
            self.channels.modify_channel_by_id(
                &mut *self.storage,
                ChannelId::Group(gid),
                |channel| {
                    if let TypingSet::GroupTyping(ref mut map) = channel.typing {
                        match action {
                            TypingAction::Started => {
                                map.insert(sender_uuid, Instant::now());
                            }
                            TypingAction::Stopped => {
                                map.remove(&sender_uuid);
                            }
                        }
                        true
                    } else {
                        error!("Got a single typing instead of hash set on a group");
                        false
                    }
                },
            );
        } else {
            self.channels.modify_channel_by_id(
                &mut *self.storage,
                ChannelId::User(sender_uuid),
                |channel| {
                    if let TypingSet::SingleTyping(_) = channel.typing {
                        match action {
                            TypingAction::Started => {
                                channel.typing = TypingSet::SingleTyping(Some(Instant::now()));
                            }
                            TypingAction::Stopped => {
                                channel.typing = TypingSet::SingleTyping(None);
                            }
                        }
                        true
                    } else {
                        error!("Got a hash set instead of single typing on a direct chat");
                        false
                    }
                },
            );
        }
        Ok(())
    }

    pub fn add_receipt_event(&mut self, event: ReceiptEvent) {
        self.receipt_handler.add_receipt_event(event);
    }

    fn handle_receipt(&mut self, sender_uuid: Uuid, receipt: Receipt, mut timestamps: Vec<u64>) {
        let sender_channels: Vec<ChannelId> = self
            .channels()
            .iter()
            .filter(|channel| match channel.id {
                ChannelId::User(uuid) => uuid == sender_uuid,
                ChannelId::Group(_) => channel
                    .group_data
                    .as_ref()
                    .map(|group_data| group_data.members.contains(&sender_uuid))
                    .unwrap_or(false),
            })
            .map(|channel| channel.id)
            .collect();

        timestamps.sort_unstable_by_key(|&ts| Reverse(ts));
        if timestamps.is_empty() {
            return;
        }

        let mut found_channel_id = None;
        let mut messages_to_store = Vec::new();

        'outer: for channel_id in sender_channels {
            let mut messages = self.storage.messages(channel_id).rev();
            for &ts in &timestamps {
                // Note: `&mut` is needed to advance the iterator `messages` with each `ts`.
                // Since these are sorted in reverse order, we can continue advancing messages
                // without consuming them.
                if let Some(msg) = (&mut messages)
                    .take_while(|msg| msg.arrived_at >= ts)
                    .find(|msg| msg.arrived_at == ts)
                {
                    let mut msg = msg;
                    if msg.receipt < receipt {
                        msg.receipt = msg.receipt.max(receipt);
                        messages_to_store.push(msg);
                    }
                    found_channel_id = Some(channel_id);
                }
            }

            if found_channel_id.is_some() {
                // if one ts was found, then all other ts have to be in the same channel
                break 'outer;
            }
        }

        if let Some(channel_id) = found_channel_id {
            for message in messages_to_store {
                self.store_message(channel_id, message);
            }
        }
    }

    pub(super) async fn handle_reaction(
        &mut self,
        channel_id: ChannelId,
        target_sent_timestamp: u64,
        sender_uuid: Uuid,
        emoji: String,
        HandleReactionOptions {
            remove,
            notify,
            bell,
        }: HandleReactionOptions,
    ) -> Option<()> {
        // the reaction is drawn next to the message, so it must be a single emoji, not text
        if !remove && emojis::get(&emoji).is_none() {
            warn!(%sender_uuid, "ignoring reaction that is not an emoji");
            return None;
        }
        let mut message = self
            .storage
            .message(MessageId::new(channel_id, target_sent_timestamp))?;
        let from_current_user = self.user_id == message.from_id;

        let reaction_idx = message
            .reactions
            .iter()
            .position(|(from_id, _)| from_id == &sender_uuid);
        let is_added = if let Some(idx) = reaction_idx {
            if remove {
                message.reactions.swap_remove(idx);
                false
            } else {
                message.reactions[idx].1.clone_from(&emoji);
                true
            }
        } else {
            message.reactions.push((sender_uuid, emoji.clone()));
            true
        };
        let message_text = message.message.clone();
        self.store_message(channel_id, message);

        if is_added && channel_id != ChannelId::User(self.user_id) {
            // Notification
            let mut notification = format!("reacted {emoji}");
            if let Some(text) = message_text.as_ref() {
                notification.push_str(" to: ");
                notification.push_str(text);
            }

            // makes borrow checker happy
            let channel = self.storage.channel(channel_id)?;
            let channel_name = channel.name.clone();

            let sender_name = self.name_by_id(sender_uuid).await;
            let summary = if let ChannelId::Group(_) = channel_id {
                Cow::from(format!("{sender_name} in {channel_name}"))
            } else {
                Cow::from(sender_name)
            };

            if notify {
                self.notify(&summary, &format!("{summary} {notification}"));
            }

            if bell {
                self.bell();
            }

            self.touch_channel(channel_id, from_current_user);
        }

        Some(())
    }

    fn notify(&self, summary: &str, text: &str) {
        if !self.config.notifications.enabled {
            return;
        }
        let mut notification = notify_rust::Notification::new();
        notification
            .summary(if self.config.notifications.show_message_chat {
                summary
            } else {
                "gurk"
            })
            .body(&if self.config.notifications.show_message_text {
                escape_notification_markup(text)
            } else {
                "New message!".into()
            });
        // Showing a notification is a blocking call (e.g. D-Bus)
        tokio::task::spawn_blocking(move || {
            if let Err(e) = notification.show() {
                error!("failed to send notification: {}", e);
            }
        });
    }

    fn bell(&self) {
        if self.config.bell {
            print!("\x07");
        }
    }

    // Absorbed from handlers.rs

    pub(super) fn handle_sync_message(
        &mut self,
        metadata: Metadata,
        sync_message: SyncMessage,
    ) -> anyhow::Result<()> {
        let Some(channel_id) = sync_message.channel_id() else {
            debug!("dropping a sync message not attached to a channel");
            return Ok(());
        };

        // edit message
        if let Some(SyncContent::Sent(Sent {
            edit_message:
                Some(EditMessage {
                    target_sent_timestamp: Some(target_sent_timestamp),
                    data_message:
                        Some(DataMessage {
                            body: Some(body),
                            timestamp: Some(arrived_at),
                            ..
                        }),
                }),
            ..
        })) = sync_message.content
        {
            let from_id = metadata.sender.raw_uuid();
            self.store_edited_message(
                channel_id,
                target_sent_timestamp,
                Message::text(from_id, arrived_at, body),
            )
            .context("no message to edit")?;

            self.touch_channel(channel_id, from_id == self.user_id);
        }

        Ok(())
    }

    /// Handles read notifications
    pub(crate) fn handle_read(&mut self, read: &[Read]) {
        if read.is_empty() {
            return;
        }

        let mut read_at: Vec<_> = read.iter().filter_map(|read| read.timestamp).collect();
        read_at.sort_unstable();

        let mut updates = Vec::new();
        for channel in self.channels() {
            // skip channels without unread messages
            if channel.unread_messages == 0 {
                continue;
            }

            // find the last read message in this channel
            let Some(last_read_at) = read_at.iter().rev().copied().find(|&timestamp| {
                self.storage
                    .message(MessageId::new(channel.id, timestamp))
                    .is_some()
            }) else {
                continue;
            };

            let num_unread = self.storage.messages_count_after(channel.id, last_read_at);
            updates.push((channel.id, (num_unread as u32).min(channel.unread_messages)));
        }

        // Can't iterate though channels and update them at the same time
        for (channel_id, unread_messages) in updates {
            self.channels
                .modify_channel_by_id(&mut *self.storage, channel_id, |channel| {
                    channel.unread_messages = unread_messages;
                    true
                });
        }
    }
}

trait MessageExt {
    /// Get a channel id a message
    fn channel_id(&self) -> Option<ChannelId>;
}

impl MessageExt for SyncMessage {
    fn channel_id(&self) -> Option<ChannelId> {
        // only sent sync message are attached to a conversation
        let Some(SyncContent::Sent(sent)) = &self.content else {
            return None;
        };
        if let Some(uuid) = sent.parse_destination_uuid() {
            Some(ChannelId::User(uuid))
        } else {
            let group_v2 = sent
                .message
                .as_ref()
                .and_then(|message| message.group_v2.as_ref())
                .or_else(|| {
                    sent.edit_message
                        .as_ref()?
                        .data_message
                        .as_ref()?
                        .group_v2
                        .as_ref()
                })?;
            ChannelId::from_master_key_bytes(group_v2.master_key.as_deref()?).ok()
        }
    }
}

trait SyncSentExt {
    fn parse_destination_uuid(&self) -> Option<Uuid>;
}

impl SyncSentExt for Sent {
    fn parse_destination_uuid(&self) -> Option<Uuid> {
        parse_uuid(
            self.destination_service_id.as_deref(),
            self.destination_service_id_binary.as_deref(),
        )
    }
}

fn conversation_to_channel_id(conv: &presage::proto::ConversationIdentifier) -> Option<ChannelId> {
    use presage::proto::conversation_identifier::Identifier;
    match conv.identifier.as_ref()? {
        Identifier::ThreadServiceId(s) => {
            let uuid: Uuid = s.parse().ok()?;
            Some(ChannelId::User(uuid))
        }
        Identifier::ThreadServiceIdBinary(b) => {
            let sid = ServiceId::parse_from_service_id_binary(b)?;
            Some(ChannelId::User(sid.raw_uuid()))
        }
        Identifier::ThreadGroupId(b) => {
            let bytes: [u8; 32] = b.as_slice().try_into().ok()?;
            Some(ChannelId::Group(bytes))
        }
        Identifier::ThreadE164(_) => None,
    }
}

/// Escapes text for the body of a desktop notification
///
/// On freedesktop.org notification servers the body may contain markup (e.g. `<b>`, `<a href>`,
/// `<img src>`), so the message text has to be escaped to be shown as is. Other platforms show the
/// body as plain text.
fn escape_notification_markup(text: &str) -> Cow<'_, str> {
    if cfg!(all(unix, not(target_os = "macos"))) && text.contains(['&', '<', '>']) {
        let mut escaped = String::with_capacity(text.len());
        for c in text.chars() {
            match c {
                '&' => escaped.push_str("&amp;"),
                '<' => escaped.push_str("&lt;"),
                '>' => escaped.push_str("&gt;"),
                c => escaped.push(c),
            }
        }
        Cow::Owned(escaped)
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use presage::libsignal_service::prelude::AttachmentIdentifier;

    use crate::app::tests::test_app;
    use crate::data::Channel;

    use super::*;

    fn content_from(sender: Uuid, body: ContentBody) -> Box<Content> {
        use presage::libsignal_service::protocol::DeviceId;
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
            body,
        })
    }

    const MASTER_KEY: crate::signal::GroupMasterKeyBytes = [7; 32];

    /// Group context of the channel created by [`add_group`]
    fn group_v2() -> Option<GroupContextV2> {
        Some(GroupContextV2 {
            master_key: Some(MASTER_KEY.to_vec()),
            // revision returned by SignalManagerMock::resolve_group
            revision: Some(0),
            ..Default::default()
        })
    }

    fn add_group(app: &mut App, members: Vec<Uuid>) -> ChannelId {
        let channel_id = ChannelId::from_master_key_bytes(MASTER_KEY).unwrap();
        app.store_channel(Channel {
            id: channel_id,
            name: "group".to_string(),
            group_data: Some(crate::data::GroupData {
                master_key_bytes: MASTER_KEY,
                members,
                revision: 0,
            }),
            unread_messages: 0,
            muted: false,
            typing: TypingSet::GroupTyping(Default::default()),
            expire_timer: None,
        });
        channel_id
    }

    fn remote_delete(
        sender: Uuid,
        target_sent_timestamp: u64,
        group_v2: Option<GroupContextV2>,
    ) -> Box<Content> {
        content_from(
            sender,
            ContentBody::DataMessage(DataMessage {
                delete: Some(Delete {
                    target_sent_timestamp: Some(target_sent_timestamp),
                }),
                group_v2,
                ..Default::default()
            }),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_remote_delete_by_author() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());
        let members = vec![app.user_id, alice, bob];
        let channel_id = add_group(&mut app, members);
        app.storage
            .store_message(channel_id, &Message::text(alice, 1000, "hello".into()));

        app.on_message(remote_delete(alice, 1000, group_v2()))
            .await
            .unwrap();

        let message = app
            .storage
            .message(MessageId::new(channel_id, 1000))
            .unwrap();
        assert!(message.deleted);
        assert_eq!(message.message, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_remote_delete_by_other_group_member_is_ignored() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());
        let members = vec![app.user_id, alice, bob];
        let channel_id = add_group(&mut app, members);
        app.storage
            .store_message(channel_id, &Message::text(alice, 1000, "hello".into()));

        app.on_message(remote_delete(bob, 1000, group_v2()))
            .await
            .unwrap();

        let message = app
            .storage
            .message(MessageId::new(channel_id, 1000))
            .unwrap();
        assert!(!message.deleted);
        assert_eq!(message.message.as_deref(), Some("hello"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_remote_delete_of_own_message_by_contact_is_ignored() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let channel_id = app.channels().first().unwrap().id;
        let ChannelId::User(contact) = channel_id else {
            panic!("test channel is a user channel");
        };
        // the fixture's message at 0 is from the user

        app.on_message(remote_delete(contact, 0, None))
            .await
            .unwrap();

        let message = app.storage.message(MessageId::new(channel_id, 0)).unwrap();
        assert!(!message.deleted);
        assert_eq!(message.message.as_deref(), Some("First message"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_sync_reaction_with_read_without_timestamp() {
        use presage::libsignal_service::protocol::DeviceId;
        use presage::proto::SyncMessage;

        let (mut app, _events, _sent_messages) = test_app().await;
        let channel_id = app.channels().first().unwrap().id;
        let ChannelId::User(peer) = channel_id else {
            panic!("test channel is a user channel");
        };
        let target_sent_timestamp = app.storage.messages_tail(channel_id, 1)[0].arrived_at;

        let now = chrono::Utc::now();
        let content = Content {
            metadata: Metadata {
                sender: ServiceId::Aci(app.user_id.into()),
                destination: ServiceId::Aci(app.user_id.into()),
                sender_device: DeviceId::new(2).unwrap(),
                pni_verified: None,
                client_timestamp: now,
                server_timestamp: now,
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
            body: ContentBody::SynchronizeMessage(SyncMessage {
                content: Some(SyncContent::Sent(Sent {
                    destination_service_id: Some(peer.to_string()),
                    message: Some(DataMessage {
                        reaction: Some(Reaction {
                            emoji: Some("\u{1F44D}".to_string()),
                            target_author_aci: Some(app.user_id.to_string()),
                            target_sent_timestamp: Some(target_sent_timestamp),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
                read: vec![Read::default()],
                ..Default::default()
            }),
        };

        app.on_message(Box::new(content)).await.unwrap();

        let message = app
            .storage
            .message(MessageId::new(channel_id, target_sent_timestamp))
            .unwrap();
        assert_eq!(message.reactions.len(), 1);
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn test_escape_notification_markup() {
        assert!(matches!(
            escape_notification_markup("hello"),
            Cow::Borrowed("hello")
        ));
        assert_eq!(
            escape_notification_markup("<b>a & b</b> <img src=\"file:///x\">"),
            "&lt;b&gt;a &amp; b&lt;/b&gt; &lt;img src=\"file:///x\"&gt;"
        );
    }

    /// Overwrites the unread counter of the given channel in memory and storage.
    fn set_unread(app: &mut App, channel_id: ChannelId, unread_messages: u32) {
        app.channels
            .modify_channel_by_id(&mut *app.storage, channel_id, |channel| {
                channel.unread_messages = unread_messages;
                true
            });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_store_message_out_of_range_timestamp() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let channel_id = app.channels().first().unwrap().id;
        app.on_channel_changed();

        let timestamp = u64::MAX;
        app.store_message(
            channel_id,
            Message::text(app.user_id, timestamp, "far future".to_string()),
        );

        assert_eq!(
            app.storage.message(MessageId::new(channel_id, timestamp)),
            None
        );
        assert!(app.window.as_ref().unwrap().get(timestamp).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_handle_read() {
        let (mut app, _events, _sent_messages) = test_app().await;

        // fixture channel already has "First message" at arrived_at 0
        let channel_id = app.channels().first().unwrap().id;
        app.storage.store_message(
            channel_id,
            &Message::text(app.user_id, 42, "unread message".to_string()),
        );
        set_unread(&mut app, channel_id, 2);

        // reading the older message leaves the newer one unread
        app.handle_read(&[Read {
            timestamp: Some(0),
            ..Default::default()
        }]);
        assert_eq!(app.channel(channel_id).unwrap().unread_messages, 1);

        // reading the newer message clears the counter
        app.handle_read(&[Read {
            timestamp: Some(42),
            ..Default::default()
        }]);
        assert_eq!(app.channel(channel_id).unwrap().unread_messages, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_handle_read_only_affects_matching_channel() {
        let (mut app, _events, _sent_messages) = test_app().await;

        let channel_a = app.channels().first().unwrap().id;
        app.storage
            .store_message(channel_a, &Message::text(app.user_id, 100, "a".to_string()));
        set_unread(&mut app, channel_a, 1);

        let channel_b = ChannelId::User(Uuid::new_v4());
        app.store_channel(Channel {
            id: channel_b,
            name: "other".to_string(),
            group_data: None,
            unread_messages: 1,
            muted: false,
            typing: TypingSet::new(false),
            expire_timer: None,
        });
        app.storage
            .store_message(channel_b, &Message::text(app.user_id, 200, "b".to_string()));

        // a read receipt for channel A's message must not touch channel B
        app.handle_read(&[Read {
            timestamp: Some(100),
            ..Default::default()
        }]);
        assert_eq!(app.channel(channel_a).unwrap().unread_messages, 0);
        assert_eq!(app.channel(channel_b).unwrap().unread_messages, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_incoming_message_increments_unread_in_channel_list() {
        let (mut app, _events, _sent_messages) = test_app().await;

        // channel A is the selected one
        let channel_a = app.channels().first().unwrap().id;
        assert_eq!(app.selected_channel_id(), Some(channel_a));

        // a second, unselected channel
        let other = Uuid::new_v4();
        let channel_b = ChannelId::User(other);
        app.store_channel(Channel {
            id: channel_b,
            name: "other".to_string(),
            group_data: None,
            unread_messages: 0,
            muted: false,
            typing: TypingSet::new(false),
            expire_timer: None,
        });

        app.add_message_to_channel(channel_b, Message::text(other, 1000, "hi".to_string()));
        assert_eq!(app.channel(channel_b).unwrap().unread_messages, 1);

        app.add_message_to_channel(channel_b, Message::text(other, 1001, "there".to_string()));
        assert_eq!(app.channel(channel_b).unwrap().unread_messages, 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_attachments_are_saved_in_background() {
        let (mut app, mut events, _sent_messages) = test_app().await;
        let channel_id = app.channels().first().unwrap().id;

        let message = Message {
            attachment_downloads: AttachmentDownloads::pending(2),
            ..Message::new(app.user_id, None, [], 1000, Vec::new())
        };
        assert!(!message.is_empty());
        let message_id = MessageId::new(channel_id, message.arrived_at);
        app.add_message_to_channel(channel_id, message);

        let pointer = AttachmentPointer {
            attachment_identifier: Some(AttachmentIdentifier::CdnKey("key".to_string())),
            content_type: Some("image/png".to_string()),
            size: Some(42),
            ..Default::default()
        };
        app.save_attachments(message_id, vec![pointer]);
        let Some(Event::AttachmentSaved {
            message_id: saved_id,
            attachment,
        }) = events.recv().await
        else {
            panic!("unexpected event");
        };
        assert_eq!(saved_id, message_id);

        app.on_attachment_saved(message_id, attachment);
        let downloads = |app: &App| {
            app.window
                .as_ref()
                .unwrap()
                .get(1000)
                .unwrap()
                .attachment_downloads
        };
        assert_eq!(
            downloads(&app),
            AttachmentDownloads {
                pending: 1,
                failed: 0
            }
        );

        app.on_attachment_saved(message_id, Err(anyhow!("download failed")));
        assert_eq!(
            downloads(&app),
            AttachmentDownloads {
                pending: 0,
                failed: 1
            }
        );
        let message = app.storage.message(message_id).unwrap();
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].id, "key");
    }
}

#[cfg(test)]
mod group_member_tests {
    use presage::libsignal_service::protocol::DeviceId;

    use crate::app::tests::test_app;
    use crate::data::{Channel, GroupData};
    use crate::signal::GroupMasterKeyBytes;

    use super::*;

    const MASTER_KEY: GroupMasterKeyBytes = [7; 32];

    fn group_content(sender: Uuid, data_message: DataMessage) -> Box<Content> {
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
            body: ContentBody::DataMessage(DataMessage {
                group_v2: Some(GroupContextV2 {
                    master_key: Some(MASTER_KEY.to_vec()),
                    // revision returned by SignalManagerMock::resolve_group
                    revision: Some(0),
                    ..Default::default()
                }),
                ..data_message
            }),
        })
    }

    /// Creates a group channel with the user and `member` as members
    fn add_group(app: &mut App, member: Uuid) -> ChannelId {
        let channel_id = ChannelId::from_master_key_bytes(MASTER_KEY).unwrap();
        let members = vec![app.user_id, member];
        app.store_channel(Channel {
            id: channel_id,
            name: "group".to_string(),
            group_data: Some(GroupData {
                master_key_bytes: MASTER_KEY,
                members,
                revision: 0,
            }),
            unread_messages: 0,
            muted: false,
            typing: TypingSet::GroupTyping(Default::default()),
            expire_timer: None,
        });
        channel_id
    }

    fn text(body: &str, timestamp: u64) -> DataMessage {
        DataMessage {
            body: Some(body.to_string()),
            timestamp: Some(timestamp),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_group_message_from_member() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let member = Uuid::new_v4();
        let channel_id = add_group(&mut app, member);

        app.on_message(group_content(member, text("hi", 1000)))
            .await
            .unwrap();

        let message = app
            .storage
            .message(MessageId::new(channel_id, 1000))
            .unwrap();
        assert_eq!(message.from_id, member);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_group_message_from_non_member_is_dropped() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let channel_id = add_group(&mut app, Uuid::new_v4());

        let result = app
            .on_message(group_content(Uuid::new_v4(), text("hi", 1000)))
            .await;

        assert!(result.is_err());
        assert_eq!(app.storage.message(MessageId::new(channel_id, 1000)), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_group_reaction_from_non_member_is_dropped() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let member = Uuid::new_v4();
        let channel_id = add_group(&mut app, member);
        app.storage
            .store_message(channel_id, &Message::text(member, 1000, "hi".into()));

        let reaction = DataMessage {
            reaction: Some(Reaction {
                emoji: Some("\u{1F44D}".to_string()),
                target_author_aci: Some(member.to_string()),
                target_sent_timestamp: Some(1000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let result = app
            .on_message(group_content(Uuid::new_v4(), reaction))
            .await;

        assert!(result.is_err());
        let message = app
            .storage
            .message(MessageId::new(channel_id, 1000))
            .unwrap();
        assert!(message.reactions.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_group_edit_from_non_member_is_dropped() {
        let (mut app, _events, _sent_messages) = test_app().await;
        let member = Uuid::new_v4();
        let channel_id = add_group(&mut app, member);
        app.storage
            .store_message(channel_id, &Message::text(member, 1000, "hi".into()));

        let mut content = group_content(Uuid::new_v4(), text("edited", 2000));
        let ContentBody::DataMessage(data_message) = content.body else {
            unreachable!()
        };
        content.body = ContentBody::EditMessage(EditMessage {
            target_sent_timestamp: Some(1000),
            data_message: Some(data_message),
        });
        let result = app.on_message(content).await;

        assert!(result.is_err());
        let message = app
            .storage
            .message(MessageId::new(channel_id, 1000))
            .unwrap();
        assert_eq!(message.message.as_deref(), Some("hi"));
    }
}
