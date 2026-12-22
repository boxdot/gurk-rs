//! Implementation of [`crate::signal::SignalManager`] via `presage`

use std::{path::PathBuf, pin::Pin};

use anyhow::Context;
use async_trait::async_trait;
use presage::libsignal_service::prelude::ProfileKey;
use presage::libsignal_service::protocol::ServiceId;
use presage::libsignal_service::sender::AttachmentSpec;
use presage::manager::Registered;
use presage::model::contacts::Contact;
use presage::model::groups::Group;
use presage::proto::data_message::{Delete, Quote, Reaction};
use presage::proto::{
    AttachmentPointer, DataMessage, EditMessage, GroupContextV2, ReceiptMessage, SyncMessage,
};
use presage::store::ContentsStore;
use presage::{
    libsignal_service::content::{Content, ContentBody},
    model::messages::Received,
};
use presage_store_sqlite::SqliteStore;
use sha2::Digest;
use tokio::sync::oneshot;
use tokio_stream::{Stream, StreamExt};
use tracing::{error, warn};
use uuid::Uuid;

use crate::data::{Channel, ChannelId, GroupData, Message};
use crate::receipt::Receipt;
use crate::util::utc_now_timestamp_msec;

use super::{
    Attachment, GroupMasterKeyBytes, LocalPool, ProfileKeyBytes, Recipient, ResolvedGroup,
    SignalManager, attachment,
};

pub(super) struct PresageManager {
    manager: presage::Manager<SqliteStore, Registered>,
    data_dir: PathBuf,
    local_pool: LocalPool,
}

impl PresageManager {
    pub(super) fn new(
        manager: presage::Manager<SqliteStore, Registered>,
        data_dir: PathBuf,
        local_pool: LocalPool,
    ) -> Self {
        Self {
            manager,
            data_dir,
            local_pool,
        }
    }
}

#[async_trait(?Send)]
impl SignalManager for PresageManager {
    fn clone_boxed(&self) -> Box<dyn SignalManager> {
        Box::new(Self::new(
            self.manager.clone(),
            self.data_dir.clone(),
            self.local_pool.clone(),
        ))
    }

    fn user_id(&self) -> Uuid {
        self.manager.registration_data().service_ids.aci
    }

    async fn lookup_recipient(&mut self, recipient: Recipient) -> anyhow::Result<Option<Uuid>> {
        let aci = match recipient {
            Recipient::Username(name) => self.manager.lookup_username(&name).await?,
            #[cfg(feature = "phone-lookup")]
            Recipient::Phone(number) => {
                let results = self
                    .manager
                    .discover_contacts_by_phone_number([&number])
                    .await?;
                match results.as_slice() {
                    [] => None,
                    [(returned, service_id)] if returned == &number => match service_id {
                        Some(ServiceId::Aci(aci)) => Some(*aci),
                        Some(ServiceId::Pni(_)) | None => None,
                    },
                    _ => anyhow::bail!("unexpected contact discovery response"),
                }
            }
        };
        Ok(aci.map(Uuid::from))
    }

    async fn resolve_group(
        &mut self,
        master_key_bytes: GroupMasterKeyBytes,
    ) -> anyhow::Result<ResolvedGroup> {
        let decrypted_group = self
            .manager
            .store()
            .group(master_key_bytes)
            .await?
            .context("no group found")?;

        let mut members = Vec::with_capacity(decrypted_group.members.len());
        let mut profile_keys = Vec::with_capacity(decrypted_group.members.len());
        for member in decrypted_group.members {
            members.push(member.aci.into());
            profile_keys.push(member.profile_key.bytes);
        }

        let name = decrypted_group.title;
        let group_data = GroupData {
            master_key_bytes,
            members,
            revision: decrypted_group.revision,
        };

        Ok(ResolvedGroup {
            name,
            group_data,
            profile_keys,
        })
    }

    fn save_attachment(
        &self,
        attachment_pointer: AttachmentPointer,
    ) -> oneshot::Receiver<anyhow::Result<Attachment>> {
        let (tx, rx) = oneshot::channel();
        let manager = self.manager.clone();
        let data_dir = self.data_dir.clone();
        self.local_pool.spawn(move || async move {
            let attachment = match manager.get_attachment(&attachment_pointer).await {
                Ok(data) => attachment::save(&data_dir, attachment_pointer, &data),
                Err(error) => Err(error.into()),
            };
            let _ = tx.send(attachment);
        });
        rx
    }

    fn send_receipt(&self, sender_uuid: Uuid, timestamps: Vec<u64>, receipt: Receipt) {
        let now_timestamp = utc_now_timestamp_msec();
        let data_message = ReceiptMessage {
            r#type: Some(receipt.to_i32()),
            timestamp: timestamps,
        };

        let mut manager = self.manager.clone();
        self.local_pool.spawn(move || async move {
            let body = ContentBody::ReceiptMessage(data_message);
            if let Err(error) = manager
                .send_message(ServiceId::Aci(sender_uuid.into()), body, now_timestamp)
                .await
            {
                error!(%error, %sender_uuid, "failed to send receipt");
            }
        });
    }

    fn send_text(
        &self,
        channel: &Channel,
        text: String,
        quote_message: Option<&Message>,
        edit_message_timestamp: Option<u64>,
        attachments: Vec<(AttachmentSpec, Vec<u8>)>,
    ) -> (Message, oneshot::Receiver<anyhow::Result<()>>) {
        let message: String = crate::emoji::replace_shortcodes(&text).into_owned();
        let has_attachments = !attachments.is_empty();

        let timestamp = utc_now_timestamp_msec();

        let quote = quote_message.map(|message| Quote {
            id: Some(message.arrived_at),
            author_aci: None,
            text: message.message.clone(),
            body_ranges: message.body_ranges.iter().map(From::from).collect(),
            author_aci_binary: Some(message.from_id.as_bytes().to_vec()),
            ..Default::default()
        });
        let quote_message = quote.clone().and_then(Message::from_quote).map(Box::new);

        let mut data_message = DataMessage {
            body: Some(message.clone()),
            quote,
            expire_timer: channel.expire_timer,
            ..Default::default()
        };

        let mut saved_attachments: Vec<Attachment> = Vec::new();
        if has_attachments {
            for (spec, data) in &attachments {
                let attachment_pointer = AttachmentPointer {
                    content_type: Some(spec.content_type.clone()),
                    size: Some(spec.length as u32),
                    digest: Some(sha2::Sha256::digest(data).to_vec()),
                    file_name: spec.file_name.clone(),
                    width: spec.width,
                    height: spec.height,
                    upload_timestamp: Some(utc_now_timestamp_msec()),
                    ..Default::default()
                };
                match attachment::save(&self.data_dir, attachment_pointer, data) {
                    Ok(attachment) => {
                        saved_attachments.push(attachment);
                    }
                    Err(error) => {
                        error!(%error, "failed to save attachment");
                    }
                }
            }
        }

        let (response_tx, response) = oneshot::channel();
        match channel.id {
            ChannelId::User(uuid) => {
                let mut manager = self.manager.clone();
                self.local_pool.spawn(move || async move {
                    if let Err(error) =
                        upload_attachments(&manager, attachments, &mut data_message).await
                    {
                        error!(%error, "failed to upload attachments");
                        let _ = response_tx.send(Err(error));
                        return;
                    }

                    let body = if let Some(target_sent_timestamp) = edit_message_timestamp {
                        ContentBody::EditMessage(EditMessage {
                            target_sent_timestamp: Some(target_sent_timestamp),
                            data_message: Some(data_message),
                        })
                    } else {
                        ContentBody::DataMessage(data_message)
                    };

                    if let Err(error) = manager
                        .send_message(ServiceId::Aci(uuid.into()), body, timestamp)
                        .await
                    {
                        error!(dest =% uuid, %error, "failed to send message");
                        let _ = response_tx.send(Err(error.into()));
                        return;
                    }
                    let _ = response_tx.send(Ok(()));
                });
            }
            ChannelId::Group(_) => {
                if let Some(group_data) = channel.group_data.as_ref() {
                    let mut manager = self.manager.clone();

                    let master_key_bytes = group_data.master_key_bytes.to_vec();
                    data_message.group_v2 = Some(GroupContextV2 {
                        master_key: Some(master_key_bytes.clone()),
                        revision: Some(group_data.revision),
                        ..Default::default()
                    });

                    self.local_pool.spawn(move || async move {
                        if let Err(error) =
                            upload_attachments(&manager, attachments, &mut data_message).await
                        {
                            error!(%error, "failed to upload attachments");
                            let _ = response_tx.send(Err(error));
                            return;
                        }

                        let body = if let Some(target_sent_timestamp) = edit_message_timestamp {
                            ContentBody::EditMessage(EditMessage {
                                target_sent_timestamp: Some(target_sent_timestamp),
                                data_message: Some(data_message),
                            })
                        } else {
                            ContentBody::DataMessage(data_message)
                        };

                        if let Err(error) = manager
                            .send_message_to_group(&master_key_bytes, body, timestamp)
                            .await
                        {
                            error!(%error, "failed to send group message");
                            let _ = response_tx.send(Err(error.into()));
                            return;
                        }
                        let _ = response_tx.send(Ok(()));
                    });
                } else {
                    error!("cannot send to broken channel without group data");
                }
            }
        }

        let message = Message {
            from_id: self.user_id(),
            message: Some(message),
            arrived_at: timestamp,
            quote: quote_message,
            attachments: saved_attachments,
            reactions: Default::default(),
            receipt: Receipt::Sent,
            body_ranges: Default::default(),
            send_failed: Default::default(),
            attachment_downloads: Default::default(),
            edit: edit_message_timestamp,
            edited: edit_message_timestamp.is_some(),
            deleted: Default::default(),
            expire_timer: channel.expire_timer,
            expires_at: channel
                .expire_timer
                .filter(|&t| t > 0)
                .map(|t| timestamp + u64::from(t) * 1000),
            link_previews: Default::default(),
        };
        (message, response)
    }

    fn send_reaction(&self, channel: &Channel, message: &Message, emoji: String, remove: bool) {
        let timestamp = utc_now_timestamp_msec();
        let target_author_uuid = message.from_id;
        let target_sent_timestamp = message.arrived_at;

        let mut data_message = DataMessage {
            reaction: Some(Reaction {
                emoji: Some(emoji.clone()),
                remove: Some(remove),
                target_author_aci_binary: Some(target_author_uuid.as_bytes().to_vec()),
                target_author_aci: None,
                target_sent_timestamp: Some(target_sent_timestamp),
            }),
            ..Default::default()
        };

        match (channel.id, channel.group_data.as_ref()) {
            (ChannelId::User(uuid), _) => {
                let mut manager = self.manager.clone();
                let body = ContentBody::DataMessage(data_message);
                self.local_pool.spawn(move || async move {
                    if let Err(e) = manager
                        .send_message(ServiceId::Aci(uuid.into()), body, timestamp)
                        .await
                    {
                        // TODO: Proper error handling
                        error!("failed to send reaction {} to {}: {}", &emoji, uuid, e);
                    }
                });
            }
            (ChannelId::Group(_), Some(group_data)) => {
                let mut manager = self.manager.clone();

                let master_key_bytes = group_data.master_key_bytes.to_vec();
                data_message.group_v2 = Some(GroupContextV2 {
                    master_key: Some(master_key_bytes.clone()),
                    revision: Some(group_data.revision),
                    ..Default::default()
                });

                self.local_pool.spawn(move || async move {
                    if let Err(e) = manager
                        .send_message_to_group(&master_key_bytes, data_message, timestamp)
                        .await
                    {
                        // TODO: Proper error handling
                        error!("failed to send group reaction {}: {}", &emoji, e);
                    }
                });
            }
            _ => {
                error!("cannot send to broken channel without group data");
            }
        }
    }

    fn send_delete(&self, channel: &Channel, target_sent_timestamp: u64) {
        let timestamp = utc_now_timestamp_msec();

        let mut data_message = DataMessage {
            delete: Some(Delete {
                target_sent_timestamp: Some(target_sent_timestamp),
            }),
            ..Default::default()
        };

        match (channel.id, channel.group_data.as_ref()) {
            (ChannelId::User(uuid), _) => {
                let mut manager = self.manager.clone();
                let body = ContentBody::DataMessage(data_message);
                self.local_pool.spawn(move || async move {
                    if let Err(e) = manager
                        .send_message(ServiceId::Aci(uuid.into()), body, timestamp)
                        .await
                    {
                        error!(%e, "failed to send delete to {uuid}");
                    }
                });
            }
            (ChannelId::Group(_), Some(group_data)) => {
                let mut manager = self.manager.clone();

                let master_key_bytes = group_data.master_key_bytes.to_vec();
                data_message.group_v2 = Some(GroupContextV2 {
                    master_key: Some(master_key_bytes.clone()),
                    revision: Some(group_data.revision),
                    ..Default::default()
                });

                self.local_pool.spawn(move || async move {
                    if let Err(e) = manager
                        .send_message_to_group(&master_key_bytes, data_message, timestamp)
                        .await
                    {
                        error!(%e, "failed to send group delete");
                    }
                });
            }
            _ => {
                error!("cannot send to broken channel without group data");
            }
        }
    }

    fn send_delete_for_me(&self, channel: &Channel, message: &Message) {
        let timestamp = utc_now_timestamp_msec();
        let user_id = self.user_id();

        let conversation = Some(channel_to_conversation_id(channel));
        let addressable = presage::proto::AddressableMessage {
            sent_timestamp: Some(message.arrived_at),
            author: Some(
                presage::proto::addressable_message::Author::AuthorServiceIdBinary(
                    ServiceId::Aci(message.from_id.into()).service_id_binary(),
                ),
            ),
        };
        let delete_for_me = presage::proto::sync_message::DeleteForMe {
            message_deletes: vec![
                presage::proto::sync_message::delete_for_me::MessageDeletes {
                    conversation,
                    messages: vec![addressable],
                },
            ],
            ..Default::default()
        };
        let sync_message = ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(presage::proto::sync_message::Content::DeleteForMe(
                delete_for_me,
            )),
            ..Default::default()
        });

        let mut manager = self.manager.clone();
        self.local_pool.spawn(move || async move {
            if let Err(e) = manager
                .send_message(ServiceId::Aci(user_id.into()), sync_message, timestamp)
                .await
            {
                error!(%e, "failed to send delete-for-me");
            }
        });
    }

    fn resolve_profile_name(
        &self,
        id: Uuid,
        profile_key: ProfileKeyBytes,
    ) -> oneshot::Receiver<Option<String>> {
        let (tx, rx) = oneshot::channel();
        let mut manager = self.manager.clone();
        self.local_pool.spawn(move || async move {
            let name = match manager
                .retrieve_profile_by_uuid(id, ProfileKey::create(profile_key))
                .await
            {
                Ok(profile) => profile.name.map(|name| name.given_name),
                Err(error) => {
                    error!(%error, "failed to retrieve user profile");
                    None
                }
            };
            let _ = tx.send(name);
        });
        rx
    }

    async fn profile_name(&self, id: Uuid) -> Option<String> {
        let service_id = ServiceId::Aci(id.into());
        let profile_key = self.manager.store().profile_key(&service_id).await.ok()??;
        let profile = self.manager.store().profile(id, profile_key).await.ok()??;
        let given_name = profile.name?.given_name;
        if !given_name.is_empty() {
            Some(given_name)
        } else {
            None
        }
    }

    async fn contact(&self, id: Uuid) -> Option<Contact> {
        let id = ServiceId::Aci(id.into());
        self.manager.store().contact_by_id(&id).await.ok()?
    }

    async fn receive_messages(
        &mut self,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = Box<Content>>>>> {
        Ok(Box::pin(self.manager.receive_messages().await?.filter_map(
            |received| match received {
                Received::Content(content) => Some(content),
                Received::QueueEmpty => None,
                Received::Contacts { .. } => {
                    // TODO: <https://github.com/boxdot/gurk-rs/issues/349>
                    warn!("Received contacts, but not implemented yet");
                    None
                }
                Received::DecryptionError(service_id) => {
                    error!(?service_id, "Received decryption error");
                    None
                }
            },
        )))
    }

    async fn contacts(&self) -> Box<dyn Iterator<Item = Contact>> {
        Box::new(
            self.manager
                .store()
                .contacts()
                .await
                .into_iter()
                .flatten()
                .flatten(),
        )
    }

    async fn groups(&self) -> Box<dyn Iterator<Item = (GroupMasterKeyBytes, Group)>> {
        Box::new(
            self.manager
                .store()
                .groups()
                .await
                .into_iter()
                .flatten()
                .flatten(),
        )
    }
}

fn channel_to_conversation_id(channel: &Channel) -> presage::proto::ConversationIdentifier {
    use presage::proto::conversation_identifier::Identifier;
    let identifier = match channel.id {
        ChannelId::User(uuid) => {
            Identifier::ThreadServiceIdBinary(ServiceId::Aci(uuid.into()).service_id_binary())
        }
        ChannelId::Group(group_id) => Identifier::ThreadGroupId(group_id.to_vec()),
    };
    presage::proto::ConversationIdentifier {
        identifier: Some(identifier),
    }
}

async fn upload_attachments(
    manager: &presage::Manager<SqliteStore, Registered>,
    attachments: Vec<(AttachmentSpec, Vec<u8>)>,
    data_message: &mut DataMessage,
) -> anyhow::Result<()> {
    let attachment_pointers = manager.upload_attachments(attachments).await?;
    // All or nothing: a message must not silently go out without its attachments.
    data_message.attachments = attachment_pointers
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| anyhow::anyhow!("failed to upload attachment: {error}"))?;
    Ok(())
}
