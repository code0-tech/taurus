//! Project files use the existing Aquila file protocol. Only metadata and
//! short-lived capabilities travel over gRPC. No action dispatch is involved.
mod transfer;

use crate::auth::aquila_jwt;
use async_trait::async_trait;
use code0_flow::flow_service::auth::get_authorization_metadata;
use serde_json::{Value as Json, json};
use std::time::Duration;
use taurus_core::runtime::files::{Conflict, FileOperation as Op, FileScope, FileService};
use taurus_core::types::errors::runtime_error::RuntimeError;
use tonic::{Request, transport::Channel};
use tucana::aquila::{
    self as wire, action_file_service_client::ActionFileServiceClient, file_stat::Entry,
    file_stat_request::Target,
};
use tucana::shared::{FileMetadata, file_conflict::Strategy};

type Result<T> = std::result::Result<T, RuntimeError>;
const MAX_ENTRIES: usize = 10_000;

pub struct AquilaFiles {
    channel: Channel,
    secret: String,
    http: reqwest::Client,
}

impl AquilaFiles {
    pub fn new(channel: Channel, secret: String) -> Self {
        let http = transfer::client_builder()
            .build()
            .expect("create project file HTTP client");
        Self {
            channel,
            secret,
            http,
        }
    }
}

struct Session<'a> {
    service: &'a AquilaFiles,
    scope: &'a FileScope,
}

fn error(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new("T-TAURUS-000004", "ProjectFileError", message)
}

fn strategy(value: Conflict) -> i32 {
    match value {
        Conflict::Rename => Strategy::Rename as i32,
        Conflict::Replace => Strategy::Replace as i32,
        Conflict::Fail => Strategy::Fail as i32,
    }
}

fn reference(file: FileMetadata) -> Json {
    let mut value = json!({
        "id":file.id, "fileName":file.file_name, "contentType":file.content_type,
        "size":file.byte_size, "checksum":file.checksum
    });
    if let Some(expiry) = file.expires_at {
        value["expiresAt"] = expiry.into();
    }
    value
}

// All file RPCs have the same scope and failure envelope. Set both scope
// fields here so a new operation cannot accidentally omit them.
macro_rules! file_rpc {
    ($method:ident, $message:ident, $reply:ident, $variant:ident, $out:ty) => {
        async fn $method(&self, mut message: wire::$message) -> Result<$out> {
            message.project_id = self.scope.project_id;
            message
                .execution_identifier
                .clone_from(&self.scope.execution_id);
            let mut request = Request::new(message);
            *request.metadata_mut() = get_authorization_metadata(&aquila_jwt(&self.service.secret));
            let mut client = ActionFileServiceClient::new(self.service.channel.clone());
            let response = client
                .$method(request)
                .await
                .map_err(|status| {
                    error(format!("Aquila file request failed ({:?}).", status.code()))
                })?
                .into_inner();
            match response.data {
                Some(wire::$reply::Data::$variant(value)) => Ok(value),
                Some(wire::$reply::Data::Failure(failure)) => Err(RuntimeError::new(
                    failure.code,
                    failure.category,
                    failure.message,
                )),
                None => Err(error("Aquila returned an empty file response.")),
            }
        }
    };
}

impl Session<'_> {
    file_rpc!(
        stat,
        FileStatRequest,
        file_stat_response,
        Stat,
        wire::FileStat
    );
    file_rpc!(
        list_folder,
        FolderListRequest,
        folder_list_response,
        Listing,
        tucana::shared::FolderListing
    );
    file_rpc!(
        create_folder,
        FolderCreateRequest,
        folder_create_response,
        Folder,
        tucana::shared::FolderMetadata
    );
    file_rpc!(
        delete_folder,
        FolderDeleteRequest,
        folder_delete_response,
        Result,
        wire::FolderDeleteResult
    );
    file_rpc!(
        move_folder,
        FolderMoveRequest,
        folder_move_response,
        Folder,
        tucana::shared::FolderMetadata
    );
    file_rpc!(
        move_file,
        FileMoveRequest,
        file_move_response,
        File,
        FileMetadata
    );
    file_rpc!(
        delete_file,
        FileDeleteRequest,
        file_delete_response,
        File,
        FileMetadata
    );
    file_rpc!(
        request_upload,
        FileUploadUrlRequest,
        file_upload_url_response,
        Upload,
        wire::FileUploadUrl
    );
    file_rpc!(
        request_download,
        FileDownloadUrlRequest,
        file_download_url_response,
        Download,
        wire::FileDownloadUrl
    );

    async fn lookup(&self, target: Target) -> Result<Option<Entry>> {
        Ok(self
            .stat(wire::FileStatRequest {
                target: Some(target),
                ..Default::default()
            })
            .await?
            .entry)
    }

    async fn current(&self, id: i64) -> Result<FileMetadata> {
        match self.lookup(Target::FileId(id)).await? {
            Some(Entry::File(file)) => Ok(file),
            _ => Err(error("The selected file is no longer available.")),
        }
    }

    async fn download_url(&self, id: i64) -> Result<wire::FileDownloadUrl> {
        self.request_download(wire::FileDownloadUrlRequest {
            id,
            ..Default::default()
        })
        .await
    }

    async fn move_to(&self, id: i64, destination_path: String, conflict: Conflict) -> Result<Json> {
        self.move_file(wire::FileMoveRequest {
            source: Some(wire::file_move_request::Source::FileId(id)),
            destination_path,
            on_conflict: strategy(conflict),
            ..Default::default()
        })
        .await
        .map(reference)
    }

    async fn list(
        &self,
        path: String,
        recursive: bool,
        pattern: String,
        folders: bool,
    ) -> Result<Json> {
        let mut files = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .list_folder(wire::FolderListRequest {
                    path: path.clone(),
                    recursive,
                    pattern: pattern.clone(),
                    cursor: cursor.clone(),
                    limit: if folders { 1 } else { 1000 },
                    ..Default::default()
                })
                .await?;
            // Folders are returned in full on page one.
            if folders {
                if page.folders.len() > MAX_ENTRIES {
                    return Err(error("Too many folders. Choose a narrower path."));
                }
                return Ok(Json::Array(
                    page.folders.into_iter().map(|f| f.path.into()).collect(),
                ));
            }
            if files.len() + page.files.len() > MAX_ENTRIES {
                return Err(error(
                    "More than 10,000 files. Choose a narrower path or filename pattern.",
                ));
            }
            let empty = page.files.is_empty();
            files.extend(page.files.into_iter().map(reference));
            let Some(next) = page.next_cursor.filter(|c| !c.is_empty()) else {
                break;
            };
            if empty || cursor.as_ref() == Some(&next) {
                return Err(error("File listing did not advance."));
            }
            cursor = Some(next);
        }
        Ok(Json::Array(files))
    }

    async fn run(&self, op: Op) -> Result<Json> {
        match op {
            Op::Write {
                path,
                content_type,
                body,
                conflict,
            } => {
                let length = body.len() as u64;
                self.upload(&path, content_type, body.into(), Some(length), conflict)
                    .await
            }
            Op::Fetch { url, name } => self.fetch(url, name).await,
            Op::ReadText(id) => self.read(id, false).await,
            Op::ReadJson(id) => self.read(id, true).await,
            Op::ByPath(path) => Ok(match self.lookup(Target::Path(path)).await? {
                Some(Entry::File(file)) => reference(file),
                _ => Json::Null,
            }),
            Op::Path(id) => Ok(self.current(id).await?.path.into()),
            Op::Exists(path) => Ok(Json::Bool(
                path.trim().is_empty()
                    || path == "/"
                    || self.lookup(Target::Path(path)).await?.is_some(),
            )),
            Op::DownloadUrl(id) => Ok(self.download_url(id).await?.url.into()),
            Op::ListFiles {
                path,
                recursive,
                pattern,
            } => self.list(path, recursive, pattern, false).await,
            Op::ListFolders { path, recursive } => {
                self.list(path, recursive, String::new(), true).await
            }
            Op::CreateFolder(path) => Ok(self
                .create_folder(wire::FolderCreateRequest {
                    path,
                    ..Default::default()
                })
                .await?
                .path
                .into()),
            Op::Move {
                id,
                destination,
                conflict,
            } => self.move_to(id, destination, conflict).await,
            Op::Rename { id, name, conflict } => {
                let current = self.current(id).await?;
                let parent = current
                    .path
                    .rsplit_once('/')
                    .map_or("", |(parent, _)| parent);
                let destination = format!("{parent}/{name}");
                if matches!(
                    self.lookup(Target::Path(destination.clone())).await?,
                    Some(Entry::Folder(_))
                ) {
                    return Err(error("A folder already has that name."));
                }
                self.move_to(id, destination, conflict).await
            }
            Op::Copy {
                id,
                destination,
                conflict,
            } => self.copy(id, destination, conflict).await,
            Op::Delete(id) => {
                self.delete_file(wire::FileDeleteRequest {
                    target: Some(wire::file_delete_request::Target::FileId(id)),
                    ..Default::default()
                })
                .await?;
                Ok(Json::Bool(true))
            }
            Op::MoveFolder { path, destination } => Ok(self
                .move_folder(wire::FolderMoveRequest {
                    path,
                    destination_path: destination,
                    ..Default::default()
                })
                .await?
                .path
                .into()),
            Op::DeleteFolder { path, recursive } => Ok(self
                .delete_folder(wire::FolderDeleteRequest {
                    path,
                    recursive,
                    ..Default::default()
                })
                .await?
                .deleted_files
                .into()),
        }
    }
}

#[async_trait]
impl FileService for AquilaFiles {
    async fn execute(&self, scope: &FileScope, operation: Op) -> Result<Json> {
        let session = Session {
            service: self,
            scope,
        };
        // Bound the whole operation, including pagination, DNS and all transfers.
        tokio::time::timeout(Duration::from_secs(300), session.run(operation))
            .await
            .map_err(|_| error("Project file operation timed out."))?
    }
}
