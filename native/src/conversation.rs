use crate::{
    Project, is_project_id, open_local_file,
    project_entries::{checked_project_directory, rename_without_replacement},
    project_management::{has_one_link, is_link},
    stage_file,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

const MAX_HISTORY_BYTES: u64 = 64 * 1024 * 1024;
const CHATS_DIRECTORY: &str = ".refract-chats";

mod attachments;
mod draft;
mod turn;
pub use attachments::{
    MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS, attach_conversation_files, attach_conversation_image,
    is_supported_conversation_attachment, partition_supported_conversation_attachments,
    read_conversation_image, supported_attachment_extension,
};
pub use draft::{ConversationDraft, load_conversation_draft, save_conversation_draft};
pub use turn::{ConversationTurn, Provider, StartTurn, TurnContext, begin_conversation_turn};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ConversationId(String);

impl Default for ConversationId {
    fn default() -> Self {
        Self("default".into())
    }
}

impl ConversationId {
    pub fn parse(id: &str) -> io::Result<Self> {
        if id != "default" && !is_project_id(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid chat ID",
            ));
        }
        Ok(Self(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn is_default(&self) -> bool {
        self.0 == "default"
    }
}

#[derive(Clone, Debug)]
pub struct ConversationSummary {
    pub id: ConversationId,
    pub title: String,
    pub provider: Option<Provider>,
    pub last_activity: Option<SystemTime>,
    pub pin_order: Option<usize>,
    recent_order: Option<usize>,
    pub draft_preview: Option<String>,
}

impl ConversationSummary {
    pub fn sidebar_sort_key(&self) -> impl Ord + use<> {
        (
            self.pin_order.unwrap_or(usize::MAX),
            self.recent_order.filter(|_| self.draft_preview.is_none()),
            std::cmp::Reverse(self.last_activity),
        )
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct Conversation {
    pub title: Option<String>,
    pub provider: Option<String>,
    #[serde(rename = "lastActivity")]
    pub last_activity: Option<SystemTime>,
    #[serde(default)]
    pub messages: Vec<Message>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    User {
        text: String,
        attachments: Option<Vec<Attachment>>,
        /// True for a message submitted while the previous turn was still
        /// running (live steering). Absent in older history files.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steered: bool,
    },
    Assistant {
        text: String,
    },
    Error {
        text: String,
    },
    Handoff {
        from: String,
        to: String,
        status: String,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Attachment {
    pub token: String,
    pub name: String,
}

impl Conversation {
    pub fn draft_summary(
        &self,
        id: ConversationId,
        root: &Path,
        draft: &ConversationDraft,
    ) -> Option<ConversationSummary> {
        let mut summary = self.summary(id, root, draft)?;
        if let Ok(sidebar) = load_sidebar(root) {
            sidebar.apply(&mut summary);
        }
        Some(summary)
    }

    fn summary(
        &self,
        id: ConversationId,
        root: &Path,
        draft: &ConversationDraft,
    ) -> Option<ConversationSummary> {
        if self.messages.is_empty() && self.title.is_none() && !draft.has_content() {
            return None;
        }
        let title = self
            .title
            .as_deref()
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if id.is_default() {
                    return "Chat".into();
                }
                if let Some(Message::User { text, .. }) = self
                    .messages
                    .iter()
                    .find(|message| matches!(message, Message::User { .. }))
                {
                    let mut count = 0;
                    let title: String = text
                        .chars()
                        .take_while(|character| {
                            count += character.len_utf16();
                            count <= 50
                        })
                        .collect();
                    if !title.is_empty() {
                        return title;
                    }
                }
                "New chat".into()
            });
        let last_activity = self.last_activity.or_else(|| {
            let path = conversation_file(root, &id, false).ok()?;
            legacy_activity(&path, self.messages.is_empty()).or_else(|| {
                let draft = draft::draft_path(root, &id, false).ok()?;
                legacy_activity(&draft, true)
            })
        });
        let draft_preview = draft.preview();
        let last_activity = if draft_preview.is_some() {
            draft::draft_path(root, &id, false)
                .ok()
                .and_then(|path| legacy_activity(&path, false))
                .or(last_activity)
        } else {
            last_activity
        };
        Some(ConversationSummary {
            id,
            title,
            provider: draft
                .provider
                .as_deref()
                .filter(|_| draft_preview.is_some())
                .or(self.provider.as_deref())
                .and_then(|value| Provider::parse(value).ok()),
            last_activity,
            pin_order: None,
            recent_order: None,
            draft_preview,
        })
    }
}

fn legacy_activity(path: &Path, empty: bool) -> Option<SystemTime> {
    let metadata = path.symlink_metadata().ok()?;
    if empty {
        return metadata.created().or_else(|_| metadata.modified()).ok();
    }
    metadata.modified().ok()
}

pub fn load_conversation(
    projects_dir: &Path,
    project: &Project,
    id: &ConversationId,
) -> io::Result<Conversation> {
    let root = checked_project_directory(projects_dir, project)?;
    load(&root, id)
}

pub fn list_conversations(
    projects_dir: &Path,
    project: &Project,
) -> io::Result<Vec<ConversationSummary>> {
    let root = checked_project_directory(projects_dir, project)?;
    let mut ids = std::collections::BTreeSet::new();
    ids.insert("default".to_owned());
    for directory in [CHATS_DIRECTORY, draft::DRAFTS_DIRECTORY] {
        let dir = match private_directory(&root, directory, false) {
            Ok(dir) => dir,
            Err(_) if directory == draft::DRAFTS_DIRECTORY => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) if directory == draft::DRAFTS_DIRECTORY => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let file = match entry {
                Ok(file) => file,
                Err(_) if directory == draft::DRAFTS_DIRECTORY => continue,
                Err(error) => return Err(error),
            };
            if let Some(id) = file
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| is_project_id(id))
            {
                ids.insert(id.to_owned());
            }
        }
    }

    let mut conversations = Vec::new();
    for id in ids.into_iter().map(ConversationId) {
        let history = load(&root, &id)?;
        let draft = draft::load(&root, &id).unwrap_or_default();
        conversations.extend(history.summary(id, &root, &draft));
    }
    match load_sidebar(&root) {
        Ok(sidebar) => {
            for chat in &mut conversations {
                sidebar.apply(chat);
            }
        }
        Err(error) => eprintln!("Could not read chat sidebar metadata: {error}"),
    }
    conversations.sort_by_key(ConversationSummary::sidebar_sort_key);
    Ok(conversations)
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct ChatSidebar {
    pinned: Vec<String>,
    recent: Vec<String>,
    opened: std::collections::BTreeMap<String, SystemTime>,
}

impl ChatSidebar {
    fn apply(&self, chat: &mut ConversationSummary) {
        chat.pin_order = self.pinned.iter().position(|id| id == chat.id.as_str());
        chat.recent_order = self.recent.iter().position(|id| id == chat.id.as_str());
        chat.last_activity = chat
            .last_activity
            .max(self.opened.get(chat.id.as_str()).copied());
    }
}

fn load_sidebar(root: &Path) -> io::Result<ChatSidebar> {
    let dir = match private_directory(root, CHATS_DIRECTORY, false) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ChatSidebar::default()),
        Err(error) => return Err(error),
    };
    read_sidebar(root, &sidebar_path(&dir))
}

fn sidebar_path(directory: &Path) -> PathBuf {
    directory.join("sidebar.json")
}

fn read_sidebar(root: &Path, path: &Path) -> io::Result<ChatSidebar> {
    match read_conversation(root, path)? {
        Some(data) => Ok(serde_json::from_slice(&data)?),
        None => Ok(ChatSidebar::default()),
    }
}

pub enum ChatSidebarAction<'a> {
    Open,
    PinFirst,
    PinLast,
    PinBefore(&'a ConversationId),
    ArrangeRecent(&'a [ConversationId], usize),
    Unpin,
    Remove,
}

pub fn update_chat_sidebar(
    projects_dir: &Path,
    project: &Project,
    id: &ConversationId,
    action: ChatSidebarAction<'_>,
) -> io::Result<()> {
    let root = checked_project_directory(projects_dir, project)?;
    let directory = match private_directory(
        &root,
        CHATS_DIRECTORY,
        !matches!(action, ChatSidebarAction::Remove),
    ) {
        Err(error)
            if matches!(action, ChatSidebarAction::Remove)
                && error.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(());
        }
        result => result?,
    };
    let path = sidebar_path(&directory);
    let mut sidebar = read_sidebar(&root, &path)?;
    let pinned = &mut sidebar.pinned;
    let id = id.as_str();
    match action {
        ChatSidebarAction::Open => {
            sidebar.opened.insert(id.to_owned(), SystemTime::now());
            sidebar.recent.retain(|entry| entry != id);
        }
        ChatSidebarAction::PinFirst | ChatSidebarAction::PinLast => {
            pinned.retain(|entry| entry != id);
            let index = if matches!(action, ChatSidebarAction::PinFirst) {
                0
            } else {
                pinned.len()
            };
            pinned.insert(index, id.to_owned());
        }
        ChatSidebarAction::PinBefore(target) => {
            pinned.retain(|entry| entry != id);
            let index = pinned
                .iter()
                .position(|entry| entry == target.as_str())
                .unwrap_or(pinned.len());
            pinned.insert(index, id.to_owned());
        }
        ChatSidebarAction::ArrangeRecent(rows, index) => {
            pinned.retain(|entry| entry != id);
            sidebar.recent = rows.iter().map(|row| row.as_str().to_owned()).collect();
            sidebar.recent.insert(index.min(rows.len()), id.to_owned());
        }
        ChatSidebarAction::Unpin => pinned.retain(|entry| entry != id),
        ChatSidebarAction::Remove => {
            let was_pinned = pinned.iter().any(|entry| entry == id);
            pinned.retain(|entry| entry != id);
            let recent_count = sidebar.recent.len();
            sidebar.recent.retain(|entry| entry != id);
            if sidebar.opened.remove(id).is_none()
                && !was_pinned
                && sidebar.recent.len() == recent_count
            {
                return Ok(());
            }
        }
    }
    let content = serde_json::to_vec(&sidebar)?;
    match stage_file(&path, &content) {
        Ok(staged) => {
            private_directory(&root, CHATS_DIRECTORY, false)?;
            staged.persist(path).map_err(|error| error.error)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut staged = tempfile::NamedTempFile::new_in(&directory)?;
            staged.write_all(&content)?;
            private_directory(&root, CHATS_DIRECTORY, false)?;
            staged
                .persist_noclobber(path)
                .map_err(|error| error.error)?;
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

pub fn create_conversation(projects_dir: &Path, project: &Project) -> io::Result<ConversationId> {
    checked_project_directory(projects_dir, project)?;
    Ok(ConversationId(uuid::Uuid::new_v4().to_string()))
}

pub fn delete_conversation(
    projects_dir: &Path,
    project: &Project,
    id: &ConversationId,
) -> io::Result<()> {
    let root = checked_project_directory(projects_dir, project)?;
    let history = match conversation_file(&root, id, false) {
        Ok(history) => Some(history),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let staged = match draft::draft_path(&root, id, false).and_then(|draft| {
        let metadata = draft.symlink_metadata()?;
        if !metadata.is_file() || is_link(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid chat draft",
            ));
        }
        Ok(draft)
    }) {
        Ok(draft) => {
            let parent = draft.parent().expect("draft path has a parent directory");
            let directory = tempfile::tempdir_in(parent)?;
            let staged_path = directory.path().join("draft.json");
            match fs::rename(&draft, &staged_path) {
                Ok(()) => Some((directory, draft, staged_path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(history) = history
        && let Err(error) = fs::remove_file(history)
        && error.kind() != io::ErrorKind::NotFound
    {
        if let Some((directory, draft, staged_path)) = staged
            && let Err(restore) = rename_without_replacement(&staged_path, &draft)
        {
            let preserved = directory.keep();
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "{error}. Could not restore the draft: {restore}. Draft saved in {}",
                    preserved.display()
                ),
            ));
        }
        return Err(error);
    }
    // History and draft deletion have already committed. Sidebar metadata is advisory.
    if let Err(error) = update_chat_sidebar(projects_dir, project, id, ChatSidebarAction::Remove) {
        eprintln!("Could not remove deleted chat from sidebar metadata: {error}");
    }
    Ok(())
}

pub fn rename_conversation(
    projects_dir: &Path,
    project: &Project,
    id: &ConversationId,
    title: &str,
) -> io::Result<()> {
    let title = title.trim();
    if title.is_empty() || title.encode_utf16().count() > 100 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Chat name must be between 1 and 100 characters",
        ));
    }
    let root = checked_project_directory(projects_dir, project)?;
    let path = conversation_file(&root, id, true)?;
    let original = read_conversation(&root, &path)?;
    let mut document: Map<String, Value> = match &original {
        Some(bytes) => serde_json::from_slice(bytes)?,
        None => empty_conversation(),
    };
    if !document.contains_key("lastActivity") {
        let empty = document
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
        if let Some(activity) = legacy_activity(&path, empty)
            .or_else(|| legacy_activity(&draft::draft_path(&root, id, false).ok()?, true))
        {
            document.insert("lastActivity".into(), json!(activity));
        }
    }
    document.insert("title".into(), json!(title));
    let content = serde_json::to_vec(&document)?;
    write_conversation(&root, &path, id, original.as_deref(), &content)
}

fn write_conversation(
    root: &Path,
    path: &Path,
    id: &ConversationId,
    original: Option<&[u8]>,
    content: &[u8],
) -> io::Result<()> {
    if content.len() as u64 > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The conversation file is too large",
        ));
    }
    if let Some(original) = original {
        let staged = stage_file(path, content)?;
        conversation_file(root, id, false)?;
        if read_conversation(root, path)?.as_deref() != Some(original) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The conversation changed before it could be saved",
            ));
        }
        staged.persist(path).map_err(|error| error.error)?;
    } else {
        let mut staged = tempfile::NamedTempFile::new_in(root)?;
        staged.write_all(content)?;
        staged
            .persist_noclobber(path)
            .map_err(|error| error.error)?;
    }
    Ok(())
}

fn empty_conversation() -> Map<String, Value> {
    Map::from_iter([
        ("sessionId".into(), Value::Null),
        ("messages".into(), json!([])),
    ])
}

fn private_directory(root: &Path, name: &str, create: bool) -> io::Result<PathBuf> {
    let dir = root.join(name);
    if create {
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let metadata = dir.symlink_metadata()?;
    if !metadata.is_dir() || is_link(&metadata) || dir.canonicalize()? != dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid private project directory",
        ));
    }
    Ok(dir)
}

fn conversation_file(root: &Path, id: &ConversationId, create_dir: bool) -> io::Result<PathBuf> {
    if id.is_default() {
        Ok(root.join(".refract-chat.json"))
    } else {
        Ok(private_directory(root, CHATS_DIRECTORY, create_dir)?
            .join(format!("{}.json", id.as_str())))
    }
}

fn read_conversation(root: &Path, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid conversation file",
        ));
    }
    let file = open_local_file(root, path)?;
    if !has_one_link(&file)? || file.metadata()?.len() > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid conversation file",
        ));
    }
    let mut data = Vec::new();
    file.take(MAX_HISTORY_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The conversation file is too large",
        ));
    }
    Ok(Some(data))
}

fn load(root: &Path, id: &ConversationId) -> io::Result<Conversation> {
    let path = match conversation_file(root, id, false) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Conversation::default()),
        Err(error) => return Err(error),
    };
    match read_conversation(root, &path)? {
        Some(data) => Ok(serde_json::from_slice(&data)?),
        None => Ok(Conversation::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_project;

    #[test]
    fn lists_unsent_prompts_with_or_without_history() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let fresh = create_conversation(root.path(), &project).unwrap();
        let existing = ConversationId::default();
        let project_dir = checked_project_directory(root.path(), &project).unwrap();
        let history = conversation_file(&project_dir, &existing, false).unwrap();
        fs::write(
            &history,
            r#"{"messages":[{"role":"user","text":"Earlier message"}]}"#,
        )
        .unwrap();

        for id in [&fresh, &existing] {
            let draft = ConversationDraft {
                text: "Unsent\nfollow-up".into(),
                ..Default::default()
            };
            save_conversation_draft(root.path(), &project, id, &draft).unwrap();
        }
        let chats = list_conversations(root.path(), &project).unwrap();
        assert_eq!(chats.len(), 2);
        assert!(
            chats
                .iter()
                .all(|chat| chat.draft_preview.as_deref() == Some("Unsent follow-up"))
        );
        assert!(load(&project_dir, &fresh).unwrap().messages.is_empty());
        assert_eq!(load(&project_dir, &existing).unwrap().messages.len(), 1);

        for id in [&fresh, &existing] {
            save_conversation_draft(root.path(), &project, id, &ConversationDraft::default())
                .unwrap();
        }
        let chats = list_conversations(root.path(), &project).unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, existing);
        assert!(chats[0].draft_preview.is_none());
    }

    #[test]
    fn deleting_saved_chats_removes_their_drafts_and_preserves_other_chats() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let other = create_conversation(root.path(), &project).unwrap();
        rename_conversation(root.path(), &project, &other, "Keep me").unwrap();
        for id in [
            ConversationId::default(),
            create_conversation(root.path(), &project).unwrap(),
        ] {
            rename_conversation(root.path(), &project, &id, "Delete me").unwrap();
            let draft = ConversationDraft {
                text: "Draft".into(),
                ..Default::default()
            };
            save_conversation_draft(root.path(), &project, &id, &draft).unwrap();
            delete_conversation(root.path(), &project, &id).unwrap();
            assert!(
                load_conversation_draft(root.path(), &project, &id)
                    .unwrap()
                    .text
                    .is_empty()
            );
            assert!(
                list_conversations(root.path(), &project)
                    .unwrap()
                    .iter()
                    .all(|chat| chat.id != id)
            );
        }
        assert_eq!(
            list_conversations(root.path(), &project).unwrap()[0].id,
            other
        );
    }

    #[test]
    fn failed_history_removal_preserves_the_chat_draft() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let id = ConversationId::default();
        let history = root.path().join(&project.id).join(".refract-chat.json");
        fs::create_dir(history).unwrap();
        let draft = ConversationDraft {
            text: "Keep this".into(),
            ..Default::default()
        };
        save_conversation_draft(root.path(), &project, &id, &draft).unwrap();
        assert!(delete_conversation(root.path(), &project, &id).is_err());
        assert_eq!(
            load_conversation_draft(root.path(), &project, &id)
                .unwrap()
                .text,
            draft.text
        );
    }

    #[test]
    fn persists_pinned_order_separately_from_recent_activity() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let first = ConversationId::default();
        rename_conversation(root.path(), &project, &first, "Legacy chat").unwrap();
        let second = create_conversation(root.path(), &project).unwrap();
        let third = create_conversation(root.path(), &project).unwrap();
        rename_conversation(root.path(), &project, &second, "Second").unwrap();
        rename_conversation(root.path(), &project, &third, "Third").unwrap();
        let update = |id, action| update_chat_sidebar(root.path(), &project, id, action).unwrap();
        let order = || {
            list_conversations(root.path(), &project)
                .unwrap()
                .into_iter()
                .map(|row| (row.id, row.pin_order))
                .collect::<Vec<_>>()
        };

        update(&first, ChatSidebarAction::PinFirst);
        update(&second, ChatSidebarAction::PinFirst);
        update(&third, ChatSidebarAction::PinBefore(&first));
        assert_eq!(
            order(),
            [
                (second.clone(), Some(0)),
                (third.clone(), Some(1)),
                (first.clone(), Some(2)),
            ]
        );
        update(&second, ChatSidebarAction::PinLast);
        update(&first, ChatSidebarAction::Open);
        assert_eq!(order()[2], (second.clone(), Some(2)));
        update(&first, ChatSidebarAction::Unpin);
        update(&second, ChatSidebarAction::Unpin);
        assert_eq!(
            order(),
            [
                (third.clone(), Some(0)),
                (first.clone(), None),
                (second.clone(), None),
            ]
        );

        let other_recent = [first.clone(), second.clone()];
        update(&third, ChatSidebarAction::ArrangeRecent(&other_recent, 1));
        assert_eq!(
            order(),
            [
                (first.clone(), None),
                (third.clone(), None),
                (second.clone(), None)
            ]
        );
        update(&second, ChatSidebarAction::Open);
        assert_eq!(
            order(),
            [
                (second.clone(), None),
                (first.clone(), None),
                (third.clone(), None)
            ]
        );

        update(&first, ChatSidebarAction::PinLast);
        delete_conversation(root.path(), &project, &first).unwrap();
        rename_conversation(root.path(), &project, &first, "Replacement chat").unwrap();
        assert!(order().contains(&(first.clone(), None)));
        let project_dir = checked_project_directory(root.path(), &project).unwrap();
        let sidebar = read_sidebar(
            &project_dir,
            &sidebar_path(&project_dir.join(CHATS_DIRECTORY)),
        )
        .unwrap();
        assert!(!sidebar.opened.contains_key(first.as_str()));
    }

    #[test]
    fn unreadable_sidebar_metadata_keeps_chats_available() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let id = create_conversation(root.path(), &project).unwrap();
        rename_conversation(root.path(), &project, &id, "Existing").unwrap();
        let path = sidebar_path(&root.path().join(&project.id).join(CHATS_DIRECTORY));
        fs::write(&path, b"unfinished JSON").unwrap();

        let chats = list_conversations(root.path(), &project).unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, id);
        assert!(chats[0].pin_order.is_none());
        assert!(
            update_chat_sidebar(root.path(), &project, &id, ChatSidebarAction::PinFirst).is_err()
        );
        assert_eq!(fs::read(path).unwrap(), b"unfinished JSON");
    }

    #[test]
    fn lists_chats_by_saved_activity_and_keeps_it_when_renaming() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let used = create_conversation(root.path(), &project).unwrap();
        let empty = create_conversation(root.path(), &project).unwrap();
        let project_dir = checked_project_directory(root.path(), &project).unwrap();
        let opened = SystemTime::now();
        let empty_path = conversation_file(&project_dir, &empty, true).unwrap();
        fs::write(empty_path, json!({"lastActivity": opened}).to_string()).unwrap();
        let sent = opened + std::time::Duration::from_secs(60);
        let path = conversation_file(&project_dir, &used, false).unwrap();
        fs::write(
            path,
            json!({
                "lastActivity": sent,
                "messages": [{"role": "user", "text": "Hello"}]
            })
            .to_string(),
        )
        .unwrap();

        rename_conversation(root.path(), &project, &empty, "Draft").unwrap();
        let chats = list_conversations(root.path(), &project).unwrap();
        assert_eq!(chats[0].id, used);
        assert_eq!(chats[0].last_activity, Some(sent));
        assert_eq!(chats[1].id, empty);
        assert_eq!(chats[1].last_activity, Some(opened));
    }

    #[test]
    fn reads_existing_conversation_files_without_altering_provider_or_messages() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let default = ConversationId::default();
        let folder = root.path().join(&project.id);
        assert!(
            list_conversations(root.path(), &project)
                .unwrap()
                .is_empty()
        );
        assert!(!folder.join(".refract-chat.json").exists());
        let id = create_conversation(root.path(), &project).unwrap();
        assert!(
            list_conversations(root.path(), &project)
                .unwrap()
                .is_empty()
        );
        assert!(!folder.join(CHATS_DIRECTORY).exists());
        private_directory(&folder.canonicalize().unwrap(), CHATS_DIRECTORY, true).unwrap();
        let path = folder
            .join(".refract-chats")
            .join(format!("{}.json", id.as_str()));
        let record = json!({"sessionId":"session", "provider":"opencode", "handoffPending":true, "messages":[{"role":"user", "text":"Explain", "metadata":7}, {"role":"handoff","from":"codex","to":"opencode","status":"pending"}]});
        fs::write(&path, record.to_string()).unwrap();
        assert_eq!(
            list_conversations(root.path(), &project).unwrap()[0].title,
            "Explain"
        );
        rename_conversation(root.path(), &project, &id, "  Review  ").unwrap();
        let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved.as_object_mut().unwrap().remove("title"),
            Some(json!("Review"))
        );
        saved.as_object_mut().unwrap().remove("lastActivity");
        assert_eq!(saved, record);
        assert!(rename_conversation(root.path(), &project, &id, &"🙂".repeat(51)).is_err());
        rename_conversation(root.path(), &project, &default, "Original").unwrap();
        assert_eq!(
            load_conversation(root.path(), &project, &default)
                .unwrap()
                .title
                .as_deref(),
            Some("Original")
        );
    }

    #[test]
    fn legacy_history_without_steered_reads_as_not_steered() {
        let legacy: Conversation = serde_json::from_str(
            r#"{"messages":[{"role":"user","text":"Earlier"},{"role":"user","text":"Live steer","steered":true}]}"#,
        )
        .unwrap();
        assert!(matches!(
            &legacy.messages[0],
            Message::User { steered: false, .. }
        ));
        assert!(matches!(
            &legacy.messages[1],
            Message::User { steered: true, .. }
        ));
    }

    #[test]
    fn rejects_invalid_ids_and_linked_conversation_records() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        assert!(ConversationId::parse("../main.tex").is_err());
        let id = create_conversation(root.path(), &project).unwrap();
        let folder = root.path().join(&project.id);
        let path = folder
            .join(".refract-chats")
            .join(format!("{}.json", id.as_str()));
        rename_conversation(root.path(), &project, &id, "Original").unwrap();
        let linked = folder.join("linked.json");
        fs::hard_link(&path, &linked).unwrap();
        assert!(load_conversation(root.path(), &project, &id).is_err());
        assert!(rename_conversation(root.path(), &project, &id, "Changed").is_err());
    }
}
