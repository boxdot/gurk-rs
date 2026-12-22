//! Abstraction of a Signal client

use std::path::PathBuf;
use std::pin::Pin;

use async_trait::async_trait;
use presage::libsignal_service::content::Content;
use presage::libsignal_service::sender::AttachmentSpec;
use presage::model::contacts::Contact;
use presage::model::groups::Group;
use presage::proto::AttachmentPointer;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio_stream::Stream;
use uuid::Uuid;

use crate::data::{Channel, GroupData, Message};
use crate::receipt::Receipt;

use super::{GroupMasterKeyBytes, ProfileKeyBytes};

/// Abstract functionalities of Signal required by the app, that is, dependency inversion
#[async_trait(?Send)]
pub trait SignalManager {
    fn clone_boxed(&self) -> Box<dyn SignalManager>;

    fn user_id(&self) -> Uuid;

    async fn lookup_recipient(&mut self, recipient: Recipient) -> anyhow::Result<Option<Uuid>>;

    async fn resolve_group(
        &mut self,
        master_key_bytes: GroupMasterKeyBytes,
    ) -> anyhow::Result<ResolvedGroup>;

    /// Downloads and saves an attachment in the background.
    fn save_attachment(
        &self,
        attachment_pointer: AttachmentPointer,
    ) -> oneshot::Receiver<anyhow::Result<Attachment>>;

    fn send_receipt(&self, sender_uuid: Uuid, timestamps: Vec<u64>, receipt: Receipt);

    fn send_text(
        &self,
        channel: &Channel,
        text: String,
        quote_message: Option<&Message>,
        edit_message_timestamp: Option<u64>,
        attachments: Vec<(AttachmentSpec, Vec<u8>)>,
    ) -> (Message, oneshot::Receiver<anyhow::Result<()>>);

    fn send_reaction(&self, channel: &Channel, message: &Message, emoji: String, remove: bool);

    fn send_delete(&self, channel: &Channel, target_sent_timestamp: u64);

    fn send_delete_for_me(&self, channel: &Channel, message: &Message);

    async fn profile_name(&self, id: Uuid) -> Option<String>;

    /// Resolves contact name from user's profile via Signal server
    fn resolve_profile_name(
        &self,
        id: Uuid,
        profile_key: ProfileKeyBytes,
    ) -> oneshot::Receiver<Option<String>>;

    async fn contact(&self, id: Uuid) -> Option<Contact>;

    async fn receive_messages(
        &mut self,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = Box<Content>>>>>;

    async fn contacts(&self) -> Box<dyn Iterator<Item = Contact>>;
    async fn groups(&self) -> Box<dyn Iterator<Item = (GroupMasterKeyBytes, Group)>>;
}

pub enum Recipient {
    Username(String),
    #[cfg(feature = "phone-lookup")]
    Phone(phonenumber::PhoneNumber),
}

impl Recipient {
    pub(crate) fn parse(input: &str) -> Option<Self> {
        if let Some(name) = input.strip_prefix('@') {
            presage::libsignal_service::protocol::Username::new(name).ok()?;
            return Some(Self::Username(name.to_owned()));
        }
        #[cfg(feature = "phone-lookup")]
        if let Some(digits) = input.strip_prefix('+') {
            const E164_MAX_DIGITS: usize = 15;
            if digits.len() > E164_MAX_DIGITS || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // The parser accepts and normalizes non-canonical input. Require an exact match.
            let phone = phonenumber::parse(None, input).ok()?;
            if phone.is_valid() && phone.to_string() == input {
                return Some(Self::Phone(phone));
            }
        }
        None
    }
}

pub struct ResolvedGroup {
    pub name: String,
    pub group_data: GroupData,
    pub profile_keys: Vec<ProfileKeyBytes>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    pub content_type: String,
    pub filename: PathBuf,
    pub size: u32,
}
