use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result};
use imessage_database::{
    chrono::DateTime,
    tables::{
        attachment::Attachment,
        capabilities::Capabilities,
        chat::Chat,
        chat_handle::ChatToHandle,
        handle::Handle,
        messages::{
            Message,
            models::{AttributedRange, BubbleComponent},
        },
        table::get_connection,
    },
    util::{dates::to_utc, query_context::QueryContext},
};

use crate::{
    backup::{BackupSource, attachment_source},
    model::{
        AttachmentMetaRecord, AttachmentRecord, ChatRecord, ChatSummary, ComponentRecord,
        EditEventRecord, EditRecord, ExportBundle, MessageRecord, ParticipantRecord, Progress,
        ReactionRecord, RunRecord, SourceInfo,
    },
};

pub fn build_bundle(
    source: &BackupSource,
    chat_ids: Option<&BTreeSet<i32>>,
    on_progress: &mut dyn FnMut(Progress),
) -> Result<ExportBundle> {
    on_progress(Progress {
        fraction: 0.02,
        message: "Opening the Messages database...".to_owned(),
    });

    let db = get_connection(source.database_path())
        .context("Unable to open the Messages database in this backup")?;
    let capabilities =
        Capabilities::determine(&db).context("Unable to inspect the Messages database schema")?;

    on_progress(Progress {
        fraction: 0.08,
        message: "Loading contacts and conversations...".to_owned(),
    });

    let handles = Handle::load(&db).context("Unable to load message participants")?;
    let handle_by_rowid: HashMap<i32, Handle> = handles
        .into_iter()
        .map(|handle| (handle.rowid, handle))
        .collect();

    let participants_by_chat =
        ChatToHandle::participants_by_chat(&db).context("Unable to load chat participants")?;
    let chats = Chat::by_rowid(&db).context("Unable to load conversations")?;

    let mut participant_chats: HashMap<i32, Vec<i32>> = HashMap::new();
    for (chat_id, handle_ids) in &participants_by_chat {
        for handle_id in handle_ids {
            participant_chats
                .entry(*handle_id)
                .or_default()
                .push(*chat_id);
        }
    }
    for chat_ids in participant_chats.values_mut() {
        chat_ids.sort_unstable();
    }

    let mut chat_records: Vec<ChatRecord> = chats
        .values()
        .filter(|chat| chat_ids.is_none_or(|ids| ids.contains(&chat.rowid)))
        .map(|chat| {
            let participant_ids: BTreeSet<i32> = participants_by_chat
                .get(&chat.rowid)
                .cloned()
                .unwrap_or_default();
            let participants = participant_ids
                .iter()
                .filter_map(|handle_id| {
                    handle_by_rowid
                        .get(handle_id)
                        .map(|handle| handle.id.clone())
                })
                .collect();

            ChatRecord {
                id: chat.rowid,
                identifier: chat.chat_identifier.clone(),
                name: chat.name().to_owned(),
                display_name: chat.display_name().map(str::to_owned),
                service: chat.service_name.clone(),
                participants,
                message_count: 0,
            }
        })
        .collect();
    chat_records.sort_by_key(|chat| chat.id);
    let included_chats: BTreeSet<i32> = chat_records.iter().map(|chat| chat.id).collect();

    let mut participants: Vec<ParticipantRecord> = handle_by_rowid
        .values()
        .filter(|handle| {
            chat_ids.is_none()
                || participant_chats
                    .get(&handle.rowid)
                    .is_some_and(|ids| ids.iter().any(|id| included_chats.contains(id)))
        })
        .map(|handle| ParticipantRecord {
            handle_id: handle.rowid,
            address: handle.id.clone(),
            person_centric_id: handle.person_centric_id.clone(),
            chats: participant_chats
                .get(&handle.rowid)
                .map(|ids| {
                    ids.iter()
                        .copied()
                        .filter(|id| chat_ids.is_none() || included_chats.contains(id))
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect();
    participants.sort_by_key(|participant| participant.handle_id);

    let chat_index: HashMap<i32, usize> = chat_records
        .iter()
        .enumerate()
        .map(|(index, chat)| (chat.id, index))
        .collect();

    on_progress(Progress {
        fraction: 0.15,
        message: "Reading messages...".to_owned(),
    });

    let context = QueryContext {
        selected_chat_ids: chat_ids.cloned(),
        ..Default::default()
    };
    let mut statement = Message::stream_rows(&db, &capabilities, &context)
        .context("Unable to prepare the message query")?;

    let mut messages = Vec::new();
    let mut attachments = Vec::new();
    let mut reactions = Vec::new();
    let mut edits = Vec::new();

    let mut processed = 0usize;
    for row in Message::rows(&mut statement, [])? {
        let message = row.context("Unable to decode a message row")?;

        if let Some(chat_id) = message.chat_id
            && let Some(index) = chat_index.get(&chat_id)
        {
            chat_records[*index].message_count += 1;
        }

        let sender = message
            .handle_id
            .and_then(|handle_id| handle_by_rowid.get(&handle_id))
            .map(|handle| handle.id.clone());

        let message_attachments =
            Attachment::from_message(&db, &message, &capabilities).unwrap_or_default();
        for attachment in &message_attachments {
            attachments.push(attachment_record(source, &message.guid, attachment));
        }

        if let Some(reaction_type) = message.associated_message_type {
            let target_guid = message
                .clean_associated_guid()
                .map(|(_, guid)| guid.to_owned())
                .or_else(|| message.associated_message_guid.clone());
            reactions.push(ReactionRecord {
                message_guid: message.guid.clone(),
                target_guid,
                reaction_type: Some(reaction_type),
                reaction: reaction_label(reaction_type).map(str::to_owned),
                emoji: message.associated_message_emoji.clone(),
                sender: sender.clone(),
                date: date_string(message.date()),
                is_from_me: message.is_from_me,
            });
        }

        if let Some(edited) = &message.edited_parts {
            for (part_index, part) in edited.parts.iter().enumerate() {
                if part.edit_history.is_empty()
                    && matches!(
                        part.status,
                        imessage_database::message_types::edited::EditStatus::Original
                    )
                {
                    continue;
                }

                edits.push(EditRecord {
                    message_guid: message.guid.clone(),
                    part_index,
                    status: format!("{:?}", part.status),
                    events: part
                        .edit_history
                        .iter()
                        .map(|event| EditEventRecord {
                            date: to_utc(event.date).ok().map(|date| date.to_rfc3339()),
                            text: event.text.clone(),
                            guid: event.guid.clone(),
                        })
                        .collect(),
                });
            }
        }

        messages.push(message_record(&message, sender));
        processed += 1;

        if processed.is_multiple_of(500) {
            on_progress(Progress {
                fraction: 0.15,
                message: format!("Read {processed} messages..."),
            });
        }
    }

    messages.sort_by(|left, right| {
        left.date
            .cmp(&right.date)
            .then_with(|| left.rowid.cmp(&right.rowid))
    });

    let attachment_count = attachments.len();
    let message_count = messages.len();

    Ok(ExportBundle {
        generated_at: imessage_database::chrono::Utc::now().to_rfc3339(),
        source: SourceInfo {
            kind: if source.is_encrypted() {
                "ios-backup-encrypted".to_owned()
            } else {
                "ios-backup".to_owned()
            },
            encrypted: source.is_encrypted(),
            device_name: source.device_name().map(str::to_owned),
            product_version: source.product_version().map(str::to_owned),
            chat_count: chat_records.len(),
            message_count,
            attachment_count,
        },
        chats: chat_records,
        participants,
        messages,
        attachments,
        reactions,
        edits,
    })
}

/// List the conversations in a backup without reading every message.
///
/// The picker only needs names, participants, message counts, and the last
/// activity date, so this deliberately avoids [`build_bundle`].
pub fn list_chats(source: &BackupSource) -> Result<Vec<ChatSummary>> {
    let db = get_connection(source.database_path())
        .context("Unable to open the Messages database in this backup")?;

    list_chats_from_db(&db)
}

fn list_chats_from_db(db: &imessage_database::rusqlite::Connection) -> Result<Vec<ChatSummary>> {
    let handles = Handle::load(db).context("Unable to load message participants")?;
    let handle_by_rowid: HashMap<i32, Handle> = handles
        .into_iter()
        .map(|handle| (handle.rowid, handle))
        .collect();

    let participants_by_chat =
        ChatToHandle::participants_by_chat(db).context("Unable to load chat participants")?;
    let chats = Chat::by_rowid(db).context("Unable to load conversations")?;
    let last_activity =
        ChatToHandle::get_last_activity(db).context("Unable to read conversation activity")?;

    let mut message_counts: HashMap<i32, i64> = HashMap::new();
    let mut statement = db
        .prepare("SELECT chat_id, COUNT(*) FROM chat_message_join GROUP BY chat_id")
        .context("Unable to count messages in each conversation")?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, i32>(0)?, row.get::<_, i64>(1)?)))
        .context("Unable to count messages in each conversation")?;
    for row in rows {
        let (chat_id, count) = row?;
        message_counts.insert(chat_id, count);
    }

    let mut summaries: Vec<ChatSummary> = chats
        .values()
        .map(|chat| {
            let participants = participants_by_chat
                .get(&chat.rowid)
                .into_iter()
                .flatten()
                .filter_map(|handle_id| handle_by_rowid.get(handle_id))
                .map(|handle| handle.id.clone())
                .collect();

            ChatSummary {
                id: chat.rowid,
                name: chat.name().to_owned(),
                identifier: chat.chat_identifier.clone(),
                service: chat.service_name.clone(),
                participants,
                message_count: message_counts.get(&chat.rowid).copied().unwrap_or(0),
                last_activity: last_activity
                    .get(&chat.rowid)
                    .and_then(|date| to_utc(*date).ok())
                    .map(|date| date.to_rfc3339()),
            }
        })
        .collect();

    summaries.sort_by(|left, right| {
        right
            .last_activity
            .cmp(&left.last_activity)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });

    Ok(summaries)
}

fn message_record(message: &Message, sender: Option<String>) -> MessageRecord {
    MessageRecord {
        rowid: message.rowid,
        guid: message.guid.clone(),
        chat_id: message.chat_id,
        sender,
        is_from_me: message.is_from_me,
        service: message.service.clone(),
        text: message.text.clone(),
        subject: message.subject.clone(),
        date: date_string(message.date()),
        date_delivered: date_string(message.date_delivered()),
        date_read: date_string(message.date_read()),
        date_edited: date_string(message.date_edited()),
        item_type: message.item_type,
        group_title: message.group_title.clone(),
        group_action_type: message.group_action_type,
        associated_message_guid: message.associated_message_guid.clone(),
        associated_message_type: message.associated_message_type,
        associated_message_emoji: message.associated_message_emoji.clone(),
        balloon_bundle_id: message.balloon_bundle_id.clone(),
        expressive_send_style_id: message.expressive_send_style_id.clone(),
        thread_originator_guid: message.thread_originator_guid.clone(),
        thread_originator_part: message.thread_originator_part.clone(),
        num_attachments: message.num_attachments,
        num_replies: message.num_replies,
        deleted_from: message.deleted_from,
        filter_action: message.filter_action,
        filter_sub_action: message.filter_sub_action,
        components: components(&message.components),
    }
}

fn components(components: &[BubbleComponent]) -> Vec<ComponentRecord> {
    components
        .iter()
        .map(|component| match component {
            BubbleComponent::Run(runs) => ComponentRecord {
                kind: "run".to_owned(),
                runs: runs.iter().map(run_record).collect(),
            },
            BubbleComponent::App => ComponentRecord {
                kind: "app".to_owned(),
                runs: Vec::new(),
            },
            BubbleComponent::Retracted => ComponentRecord {
                kind: "retracted".to_owned(),
                runs: Vec::new(),
            },
        })
        .collect()
}

fn run_record(run: &AttributedRange) -> RunRecord {
    RunRecord {
        start: run.start,
        end: run.end,
        effects: run
            .effects
            .iter()
            .map(|effect| format!("{effect:?}"))
            .collect(),
        attachment: run.attachment.as_ref().map(|meta| AttachmentMetaRecord {
            guid: meta.guid.clone(),
            transcription: meta.transcription.clone(),
            height: meta.height,
            width: meta.width,
            name: meta.name.clone(),
        }),
        emoji_image: run.emoji_image,
    }
}

fn attachment_record(
    source: &BackupSource,
    message_guid: &str,
    attachment: &Attachment,
) -> AttachmentRecord {
    AttachmentRecord {
        message_guid: message_guid.to_owned(),
        rowid: attachment.rowid,
        guid: attachment.guid.clone(),
        filename: attachment.filename.clone(),
        transfer_name: attachment.transfer_name.clone(),
        uti: attachment.uti.clone(),
        mime_type: attachment.mime_type.clone(),
        total_bytes: attachment.total_bytes,
        is_sticker: attachment.is_sticker,
        hide_attachment: attachment.hide_attachment,
        emoji_description: attachment.emoji_description.clone(),
        export_path: None,
        copied: false,
        error: None,
        source: attachment_source(source, attachment),
    }
}

fn date_string(
    date: Result<DateTime<imessage_database::chrono::Utc>, impl std::fmt::Debug>,
) -> Option<String> {
    date.ok().map(|date| date.to_rfc3339())
}

fn reaction_label(reaction_type: i32) -> Option<&'static str> {
    match reaction_type {
        2000 | 3000 => Some("heart"),
        2001 | 3001 => Some("thumbs_up"),
        2002 | 3002 => Some("thumbs_down"),
        2003 | 3003 => Some("haha"),
        2004 | 3004 => Some("emphasis"),
        2005 | 3005 => Some("question"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{backup::BackupSource, export::export_all};
    use imessage_database::rusqlite::Connection;

    /// Build a small but structurally valid iOS backup on disk.
    ///
    /// The Messages database only carries the tables and columns the export
    /// reads, which is enough to exercise the real backup-opening, filtering,
    /// and writing pipeline without any personal data.
    fn synthetic_backup(root: &Path) -> BackupSource {
        std::fs::create_dir_all(root.join("3d")).expect("create backup folder");

        let mut lockdown = plist::Dictionary::new();
        lockdown.insert("BuildVersion".to_owned(), plist::Value::from("21A100"));
        lockdown.insert("DeviceName".to_owned(), plist::Value::from("Test iPhone"));
        lockdown.insert("ProductType".to_owned(), plist::Value::from("iPhone15,2"));
        lockdown.insert("ProductVersion".to_owned(), plist::Value::from("17.0"));
        lockdown.insert("SerialNumber".to_owned(), plist::Value::from("TESTSERIAL"));
        lockdown.insert(
            "UniqueDeviceID".to_owned(),
            plist::Value::from("00008110-000000000000000E"),
        );

        let mut manifest = plist::Dictionary::new();
        manifest.insert("IsEncrypted".to_owned(), plist::Value::from(false));
        manifest.insert("Lockdown".to_owned(), plist::Value::from(lockdown));
        manifest.insert(
            "Applications".to_owned(),
            plist::Value::from(plist::Dictionary::new()),
        );
        plist::to_file_xml(root.join("Manifest.plist"), &plist::Value::from(manifest))
            .expect("write Manifest.plist");

        let db_path = root.join("3d/3d0d7e5fb2ce288813306e4d4636395e047a3d28");
        let db = Connection::open(&db_path).expect("open fixture database");
        db.execute_batch(
            "
            CREATE TABLE chat (
                ROWID INTEGER PRIMARY KEY,
                chat_identifier TEXT NOT NULL,
                service_name TEXT,
                display_name TEXT,
                is_filtered INTEGER,
                is_blackholed INTEGER,
                is_pending_review INTEGER
            );
            CREATE TABLE handle (
                ROWID INTEGER PRIMARY KEY,
                id TEXT NOT NULL,
                person_centric_id TEXT
            );
            CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
            CREATE TABLE chat_message_join (
                chat_id INTEGER,
                message_id INTEGER,
                message_date INTEGER
            );
            CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
            CREATE TABLE message (
                ROWID INTEGER PRIMARY KEY,
                guid TEXT,
                text TEXT,
                service TEXT,
                handle_id INTEGER,
                date INTEGER,
                is_from_me INTEGER,
                item_type INTEGER,
                associated_message_guid TEXT,
                associated_message_type INTEGER,
                associated_message_emoji TEXT,
                balloon_bundle_id TEXT,
                expressive_send_style_id TEXT,
                date_edited INTEGER,
                group_title TEXT,
                group_action_type INTEGER
            );

            INSERT INTO chat VALUES (1, '+15551234567', 'iMessage', NULL, 0, 0, 0);
            INSERT INTO chat VALUES (2, 'chat123', 'iMessage', 'Family', 0, 0, 0);
            INSERT INTO handle VALUES (1, '+15551234567', NULL);
            INSERT INTO handle VALUES (2, '+15559876543', NULL);
            INSERT INTO chat_handle_join VALUES (1, 1);
            INSERT INTO chat_handle_join VALUES (2, 1);
            INSERT INTO chat_handle_join VALUES (2, 2);

            INSERT INTO message VALUES
                (10, 'msg-10', 'hello from alice', 'iMessage', 1, 700000000, 0, 0, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
            INSERT INTO message VALUES
                (11, 'msg-11', 'reply from me', 'iMessage', 0, 700000100, 1, 0, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
            INSERT INTO message VALUES
                (12, 'msg-12', 'hello from bob', 'iMessage', 2, 700000200, 0, 0, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);

            INSERT INTO chat_message_join VALUES (1, 10, 700000000);
            INSERT INTO chat_message_join VALUES (1, 11, 700000100);
            INSERT INTO chat_message_join VALUES (2, 12, 700000200);
            ",
        )
        .expect("populate fixture database");

        BackupSource::open(root, None).expect("open synthetic backup")
    }

    fn quiet_progress(_: Progress) {}

    #[test]
    fn lists_conversations_with_counts_and_activity() {
        let db = Connection::open_in_memory().expect("in-memory database");
        db.execute_batch(
            "
            CREATE TABLE chat (
                ROWID INTEGER PRIMARY KEY,
                chat_identifier TEXT NOT NULL,
                service_name TEXT,
                display_name TEXT,
                is_filtered INTEGER,
                is_blackholed INTEGER,
                is_pending_review INTEGER
            );
            CREATE TABLE handle (
                ROWID INTEGER PRIMARY KEY,
                id TEXT NOT NULL,
                person_centric_id TEXT
            );
            CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
            CREATE TABLE chat_message_join (
                chat_id INTEGER,
                message_id INTEGER,
                message_date INTEGER
            );

            INSERT INTO chat VALUES (1, '+15551234567', 'iMessage', NULL, 0, 0, 0);
            INSERT INTO chat VALUES (2, 'chat123', 'iMessage', 'Family', 0, 0, 0);
            INSERT INTO handle VALUES (1, '+15551234567', NULL);
            INSERT INTO handle VALUES (2, '+15559876543', NULL);
            INSERT INTO chat_handle_join VALUES (1, 1);
            INSERT INTO chat_handle_join VALUES (2, 1);
            INSERT INTO chat_handle_join VALUES (2, 2);
            INSERT INTO chat_message_join VALUES (1, 10, 100);
            INSERT INTO chat_message_join VALUES (1, 11, 200);
            INSERT INTO chat_message_join VALUES (2, 12, 300);
            ",
        )
        .expect("create fixture");

        let chats = list_chats_from_db(&db).expect("list chats");

        assert_eq!(chats.len(), 2);
        // The most recently active conversation comes first.
        assert_eq!(chats[0].id, 2);
        assert_eq!(chats[0].name, "Family");
        assert_eq!(chats[0].message_count, 1);
        assert_eq!(
            chats[0].participants,
            vec!["+15551234567".to_owned(), "+15559876543".to_owned()]
        );
        assert_eq!(chats[1].id, 1);
        assert_eq!(chats[1].message_count, 2);
    }

    #[test]
    fn full_export_keeps_every_conversation() {
        let temp = tempfile::tempdir().expect("temp folder");
        let source = synthetic_backup(temp.path());

        let bundle = build_bundle(&source, None, &mut quiet_progress).expect("build bundle");

        assert_eq!(bundle.chats.len(), 2);
        assert_eq!(bundle.messages.len(), 3);
        assert_eq!(bundle.participants.len(), 2);
    }

    #[test]
    fn single_conversation_export_only_writes_that_chat() {
        let temp = tempfile::tempdir().expect("temp folder");
        let source = synthetic_backup(temp.path());

        let chats = list_chats(&source).expect("list chats from backup");
        assert_eq!(chats.len(), 2);

        let filter = BTreeSet::from([1]);
        let mut bundle = build_bundle(&source, Some(&filter), &mut quiet_progress)
            .expect("build filtered bundle");

        assert_eq!(bundle.chats.len(), 1);
        assert_eq!(bundle.chats[0].id, 1);
        assert_eq!(bundle.messages.len(), 2);
        assert_eq!(bundle.messages[0].text.as_deref(), Some("hello from alice"));
        assert_eq!(bundle.messages[1].text.as_deref(), Some("reply from me"));
        // Only the participants in the selected chat are exported.
        assert_eq!(bundle.participants.len(), 1);
        assert_eq!(bundle.participants[0].address, "+15551234567");

        let output = temp.path().join("out");
        let summary = export_all(
            &source,
            &mut bundle,
            &output,
            crate::export::Formats {
                json: true,
                csv: true,
                html: true,
            },
            &mut quiet_progress,
        )
        .expect("export filtered bundle");

        assert_eq!(summary.message_count, 2);
        assert_eq!(summary.chat_count, 1);

        let json = std::fs::read_to_string(output.join("messages.json")).expect("read json");
        assert!(json.contains("hello from alice"));
        assert!(!json.contains("hello from bob"));

        let html = std::fs::read_to_string(output.join("index.html")).expect("read html");
        assert!(html.contains("hello from alice"));
        assert!(!html.contains("hello from bob"));
    }
}
