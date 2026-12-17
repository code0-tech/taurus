//! File and folder operations share the existing taurus-file module. The
//! handler decodes workflow arguments, while the service handles storage I/O.
use crate::handler::{argument::Argument, registry::ThunkRunner};
use crate::runtime::execution::value_store::ValueStore;
use crate::runtime::files::{Conflict, FileOperation as Op};
use crate::types::{errors::runtime_error::RuntimeError, signal::Signal};
use tucana::shared::{
    helper::value::{from_json_value, to_json_value},
    number_value,
    value::Kind,
};

type InputResult<T> = Result<T, &'static str>;

struct Inputs<'a>(&'a [Argument]);

impl Inputs<'_> {
    fn value(&self, index: usize) -> InputResult<Option<&Kind>> {
        match self.0.get(index) {
            None => Ok(None),
            Some(Argument::Eval(v)) => {
                Ok(v.kind.as_ref().filter(|v| !matches!(v, Kind::NullValue(_))))
            }
            _ => Err("Expected evaluated file arguments."),
        }
    }

    fn optional_text(&self, index: usize) -> InputResult<Option<String>> {
        match self.value(index)? {
            Some(Kind::StringValue(value)) => Ok(Some(value.clone())),
            None => Ok(None),
            _ => Err("Expected text."),
        }
    }

    fn text(&self, index: usize) -> InputResult<String> {
        self.optional_text(index)?.ok_or("Missing required text.")
    }

    fn path(&self, index: usize) -> InputResult<String> {
        let path = self.text(index)?;
        if path.trim().is_empty() {
            return Err("Supply a non-empty path.");
        }
        Ok(path)
    }

    fn name(&self, index: usize) -> InputResult<String> {
        let name = self.path(index)?;
        if name.contains(['/', '\\']) || matches!(name.trim(), "." | "..") {
            return Err("A new name must be a single filename.");
        }
        Ok(name)
    }

    fn recursive(&self) -> InputResult<bool> {
        match self.value(1)? {
            None => Ok(false),
            Some(Kind::BoolValue(value)) => Ok(*value),
            _ => Err("Recursive must be a boolean."),
        }
    }

    fn conflict(&self, index: usize, default: Conflict) -> InputResult<Conflict> {
        let mode = self.optional_text(index)?.unwrap_or_default();
        match mode.trim().to_ascii_lowercase().as_str() {
            "" => Ok(default),
            "rename" => Ok(Conflict::Rename),
            "replace" => Ok(Conflict::Replace),
            "fail" => Ok(Conflict::Fail),
            _ => Err("Choose rename, replace or fail for name conflicts."),
        }
    }

    fn id(&self) -> InputResult<i64> {
        const INVALID: &str = "Select a stored file with a positive integer ID.";
        let Some(Kind::StructValue(file)) = self.value(0)? else {
            return Err(INVALID);
        };
        let Some(Kind::NumberValue(id)) = file.fields.get("id").and_then(|v| v.kind.as_ref())
        else {
            return Err(INVALID);
        };
        // Reject fractional IDs instead of rounding to an unrelated file.
        match id.number {
            Some(number_value::Number::Integer(id))
                if (1..=9_007_199_254_740_991).contains(&id) =>
            {
                Ok(id)
            }
            Some(number_value::Number::Float(id))
                if id.fract() == 0. && (1.0..=9_007_199_254_740_991.).contains(&id) =>
            {
                Ok(id as i64)
            }
            _ => Err(INVALID),
        }
    }

    fn json(&self) -> InputResult<String> {
        match self.0.first() {
            Some(Argument::Eval(value)) if matches!(value.kind, Some(Kind::StructValue(_))) => {
                Ok(to_json_value(value.clone()).to_string())
            }
            _ => Err("A JSON object is required."),
        }
    }
}

async fn execute(
    args: &[Argument],
    ctx: &ValueStore,
    decode: impl FnOnce(Inputs<'_>) -> InputResult<Op>,
) -> Signal {
    let operation = match decode(Inputs(args)) {
        Ok(operation) => operation,
        Err(message) => {
            return Signal::Failure(RuntimeError::new(
                "T-STD-00003",
                "InvalidFileArgument",
                message,
            ));
        }
    };
    let Some(files) = &ctx.files else {
        return Signal::Failure(RuntimeError::new(
            "T-STD-00004",
            "FileStorageUnavailable",
            "Project storage requires a running flow with an Aquila file service.",
        ));
    };
    match files.service.execute(&files.scope, operation).await {
        Ok(value) => Signal::Success(from_json_value(value)),
        Err(error) => Signal::Failure(error),
    }
}

#[taurus_macros::runtime_function(
    identifier = "std::file::create_text",
    module = "taurus-file",
    signature = "(content: TEXT, path: TEXT, content_type?: TEXT, on_conflict?: TEXT): FILE<TEXT>",
    name(en_US = "Create text file"),
    description(en_US = "Write UTF-8 text to a project path. Existing names receive a numeric suffix by default."),
    display_message(en_US = "Create text file ${path}"),
    alias(en_US = "create;text;file;storage;std"),
    display_icon = "tabler:file-plus",
    throws_error,
    linked_data_type_identifiers = ["TEXT","FILE"],
)]
#[parameter(
    runtime_name = "content",
    name(en_US = "Content"),
    description(en_US = "UTF-8 file contents.")
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
#[parameter(
    runtime_name = "content_type",
    optional,
    name(en_US = "Content type"),
    description(en_US = "MIME type, defaulting to text/plain with UTF-8 encoding.")
)]
#[parameter(
    runtime_name = "on_conflict",
    optional,
    name(en_US = "On conflict"),
    description(
        en_US = "Choose rename to keep both, replace to remove the previous file, or fail to stop."
    )
)]
async fn file_create_text(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::Write {
            body: a.text(0)?,
            path: a.path(1)?,
            content_type: a
                .optional_text(2)?
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "text/plain; charset=utf-8".into()),
            conflict: a.conflict(3, Conflict::Rename)?,
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::create_json",
    module = "taurus-file",
    signature = "(value: OBJECT<{}>, path: TEXT, on_conflict?: TEXT): FILE<TEXT>",
    name(en_US = "Create JSON file"),
    description(en_US = "Serialize a JSON object and save it under a project path. Missing folders are created."),
    display_message(en_US = "Create JSON file ${path}"),
    alias(en_US = "create;json;file;storage;std"),
    display_icon = "tabler:file-code",
    throws_error,
    linked_data_type_identifiers = ["OBJECT","TEXT","FILE"],
)]
#[parameter(
    runtime_name = "value",
    name(en_US = "Value"),
    description(en_US = "The JSON object to serialize.")
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
#[parameter(
    runtime_name = "on_conflict",
    optional,
    name(en_US = "On conflict"),
    description(
        en_US = "Choose rename to keep both, replace to remove the previous file, or fail to stop."
    )
)]
async fn file_create_json(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::Write {
            body: a.json()?,
            path: a.path(1)?,
            content_type: "application/json".into(),
            conflict: a.conflict(2, Conflict::Rename)?,
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::fetch_url",
    module = "taurus-file",
    signature = "(url: TEXT, file_name?: TEXT): FILE<TEXT>",
    name(en_US = "Fetch URL to file"),
    description(en_US = "Stream a public HTTP or HTTPS resource into the project. Use a direct URL without embedded credentials."),
    display_message(en_US = "Fetch URL to file ${url}"),
    alias(en_US = "fetch;url;to;file;storage;std"),
    display_icon = "tabler:cloud-download",
    throws_error,
    linked_data_type_identifiers = ["TEXT","FILE"],
)]
#[parameter(
    runtime_name = "url",
    name(en_US = "Url"),
    description(en_US = "A direct public HTTP or HTTPS URL.")
)]
#[parameter(
    runtime_name = "file_name",
    optional,
    name(en_US = "File name"),
    description(en_US = "Optional destination path, including the filename.")
)]
async fn file_fetch_url(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::Fetch {
            url: a.text(0)?,
            name: a.optional_text(1)?.filter(|v| !v.is_empty()),
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::read_text",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>): TEXT",
    name(en_US = "Read text file"),
    description(en_US = "Read up to 1 MiB of UTF-8 text from a stored file."),
    display_message(en_US = "Read text file ${file}"),
    alias(en_US = "read;text;file;storage;std"),
    display_icon = "tabler:file-text",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
async fn file_read_text(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| Ok(Op::ReadText(a.id()?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::read_json",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>): OBJECT<{}>",
    name(en_US = "Read JSON file"),
    description(en_US = "Read a UTF-8 JSON object from a project file of at most 1 MiB."),
    display_message(en_US = "Read JSON file ${file}"),
    alias(en_US = "read;json;file;storage;std"),
    display_icon = "tabler:file-code",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT","OBJECT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
async fn file_read_json(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| Ok(Op::ReadJson(a.id()?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::by_path",
    module = "taurus-file",
    signature = "(path: TEXT): FILE<TEXT> | null",
    name(en_US = "Get file by path"),
    description(en_US = "Find a file by its current project path. Missing files and folders return null."),
    display_message(en_US = "Get file by path ${path}"),
    alias(en_US = "get;file;by;path;storage;std"),
    display_icon = "tabler:file-search",
    throws_error,
    linked_data_type_identifiers = ["TEXT","FILE"],
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
async fn file_by_path(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| Ok(Op::ByPath(a.path(0)?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::path",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>): TEXT",
    name(en_US = "Get file path"),
    description(en_US = "Resolve the current absolute path, even if the file has been renamed or moved."),
    display_message(en_US = "Get file path ${file}"),
    alias(en_US = "get;file;path;storage;std"),
    display_icon = "tabler:route",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
async fn file_path(args: &[Argument], ctx: &mut ValueStore, _run: &mut ThunkRunner<'_>) -> Signal {
    execute(args, ctx, |a| Ok(Op::Path(a.id()?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::exists",
    module = "taurus-file",
    signature = "(path: TEXT): BOOLEAN",
    name(en_US = "Path exists"),
    description(en_US = "Check whether a file or folder exists at a project path. The root is always present."),
    display_message(en_US = "Path exists ${path}"),
    alias(en_US = "path;exists;storage;std"),
    display_icon = "tabler:file-check",
    throws_error,
    linked_data_type_identifiers = ["TEXT","BOOLEAN"],
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
async fn file_exists(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| Ok(Op::Exists(a.text(0)?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::url",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>): TEXT",
    name(en_US = "Get file URL"),
    description(en_US = "Create a temporary download URL. Anyone with the URL can use it until it expires."),
    display_message(en_US = "Get file URL ${file}"),
    alias(en_US = "get;file;url;storage;std"),
    display_icon = "tabler:link",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
async fn file_url(args: &[Argument], ctx: &mut ValueStore, _run: &mut ThunkRunner<'_>) -> Signal {
    execute(args, ctx, |a| Ok(Op::DownloadUrl(a.id()?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::folder::list_files",
    module = "taurus-file",
    signature = "(path: TEXT, recursive?: BOOLEAN, pattern?: TEXT): LIST<FILE<TEXT>>",
    name(en_US = "List files"),
    description(en_US = "List up to 10,000 project files, optionally matching a filename pattern."),
    display_message(en_US = "List files ${path}"),
    alias(en_US = "list;files;storage;std"),
    display_icon = "tabler:files",
    throws_error,
    linked_data_type_identifiers = ["TEXT","BOOLEAN","LIST","FILE"],
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
#[parameter(
    runtime_name = "recursive",
    optional,
    name(en_US = "Recursive"),
    description(en_US = "Include descendants. Defaults to false.")
)]
#[parameter(
    runtime_name = "pattern",
    optional,
    name(en_US = "Pattern"),
    description(en_US = "An optional filename glob such as *.pdf.")
)]
async fn folder_list_files(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::ListFiles {
            path: a.text(0)?,
            recursive: a.recursive()?,
            pattern: a.optional_text(2)?.unwrap_or_default(),
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::folder::list",
    module = "taurus-file",
    signature = "(path: TEXT, recursive?: BOOLEAN): LIST<TEXT>",
    name(en_US = "List subfolders"),
    description(en_US = "Return the absolute paths of child folders, optionally including all descendants."),
    display_message(en_US = "List subfolders ${path}"),
    alias(en_US = "list;subfolders;storage;std"),
    display_icon = "tabler:folders",
    throws_error,
    linked_data_type_identifiers = ["TEXT","BOOLEAN","LIST"],
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
#[parameter(
    runtime_name = "recursive",
    optional,
    name(en_US = "Recursive"),
    description(en_US = "Include descendants. Defaults to false.")
)]
async fn folder_list(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::ListFolders {
            path: a.text(0)?,
            recursive: a.recursive()?,
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::folder::create",
    module = "taurus-file",
    signature = "(path: TEXT): TEXT",
    name(en_US = "Create folder"),
    description(en_US = "Create a folder and its parents. Return the existing folder path if already present."),
    display_message(en_US = "Create folder ${path}"),
    alias(en_US = "create;folder;storage;std"),
    display_icon = "tabler:folder-plus",
    throws_error,
    linked_data_type_identifiers = ["TEXT"],
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
async fn folder_create(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| Ok(Op::CreateFolder(a.path(0)?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::move",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>, destination: TEXT, on_conflict?: TEXT): FILE<TEXT>",
    name(en_US = "Move file"),
    description(en_US = "Move a file to a folder or a new path. Its ID stays the same. Conflicts fail by default."),
    display_message(en_US = "Move file ${file} to ${destination}"),
    alias(en_US = "move;file;storage;std"),
    display_icon = "tabler:file-export",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
#[parameter(
    runtime_name = "destination",
    name(en_US = "Destination"),
    description(en_US = "A folder or the new full path. A trailing slash selects a folder.")
)]
#[parameter(
    runtime_name = "on_conflict",
    optional,
    name(en_US = "On conflict"),
    description(
        en_US = "Choose rename to keep both, replace to remove the previous file, or fail to stop."
    )
)]
async fn file_move(args: &[Argument], ctx: &mut ValueStore, _run: &mut ThunkRunner<'_>) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::Move {
            id: a.id()?,
            destination: a.path(1)?,
            conflict: a.conflict(2, Conflict::Fail)?,
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::rename",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>, new_name: TEXT, on_conflict?: TEXT): FILE<TEXT>",
    name(en_US = "Rename file"),
    description(en_US = "Change the filename in its current folder. Its ID stays the same. Conflicts fail by default."),
    display_message(en_US = "Rename file ${file}"),
    alias(en_US = "rename;file;storage;std"),
    display_icon = "tabler:pencil",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
#[parameter(
    runtime_name = "new_name",
    name(en_US = "New name"),
    description(en_US = "The new filename without a directory.")
)]
#[parameter(
    runtime_name = "on_conflict",
    optional,
    name(en_US = "On conflict"),
    description(
        en_US = "Choose rename to keep both, replace to remove the previous file, or fail to stop."
    )
)]
async fn file_rename(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::Rename {
            id: a.id()?,
            name: a.name(1)?,
            conflict: a.conflict(2, Conflict::Fail)?,
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::copy",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>, destination: TEXT, on_conflict?: TEXT): FILE<TEXT>",
    name(en_US = "Copy file"),
    description(en_US = "Copy a stored file to a folder or a new path. The copy gets a new ID. Conflicts fail by default."),
    display_message(en_US = "Copy file ${file} to ${destination}"),
    alias(en_US = "copy;file;storage;std"),
    display_icon = "tabler:copy",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
#[parameter(
    runtime_name = "destination",
    name(en_US = "Destination"),
    description(en_US = "A folder or the new full path. A trailing slash selects a folder.")
)]
#[parameter(
    runtime_name = "on_conflict",
    optional,
    name(en_US = "On conflict"),
    description(
        en_US = "Choose rename to keep both, replace to remove the previous file, or fail to stop."
    )
)]
async fn file_copy(args: &[Argument], ctx: &mut ValueStore, _run: &mut ThunkRunner<'_>) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::Copy {
            id: a.id()?,
            destination: a.path(1)?,
            conflict: a.conflict(2, Conflict::Fail)?,
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::file::delete",
    module = "taurus-file",
    signature = "(file: FILE<TEXT>): BOOLEAN",
    name(en_US = "Delete file"),
    description(en_US = "Delete the selected project file. References to its ID stop resolving."),
    display_message(en_US = "Delete file ${file}"),
    alias(en_US = "delete;file;storage;std"),
    display_icon = "tabler:file-x",
    throws_error,
    linked_data_type_identifiers = ["FILE","TEXT","BOOLEAN"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "A stored file in the current project.")
)]
async fn file_delete(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| Ok(Op::Delete(a.id()?))).await
}

#[taurus_macros::runtime_function(
    identifier = "std::folder::move",
    module = "taurus-file",
    signature = "(path: TEXT, destination: TEXT): TEXT",
    name(en_US = "Move folder"),
    description(en_US = "Move or rename a folder together with its entire contents. Return the new folder path."),
    display_message(en_US = "Move folder ${path} to ${destination}"),
    alias(en_US = "move;folder;storage;std"),
    display_icon = "tabler:folder-share",
    throws_error,
    linked_data_type_identifiers = ["TEXT"],
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
#[parameter(
    runtime_name = "destination",
    name(en_US = "Destination"),
    description(en_US = "A folder or the new full path. A trailing slash selects a folder.")
)]
async fn folder_move(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::MoveFolder {
            path: a.path(0)?,
            destination: a.path(1)?,
        })
    })
    .await
}

#[taurus_macros::runtime_function(
    identifier = "std::folder::delete",
    module = "taurus-file",
    signature = "(path: TEXT, recursive?: BOOLEAN): NUMBER",
    name(en_US = "Delete folder"),
    description(en_US = "Delete an empty folder or explicitly enable recursive deletion. Return the number of files removed."),
    display_message(en_US = "Delete folder ${path}"),
    alias(en_US = "delete;folder;storage;std"),
    display_icon = "tabler:folder-minus",
    throws_error,
    linked_data_type_identifiers = ["TEXT","BOOLEAN","NUMBER"],
)]
#[parameter(
    runtime_name = "path",
    name(en_US = "Path"),
    description(en_US = "Absolute project path, for example /Exports.")
)]
#[parameter(
    runtime_name = "recursive",
    optional,
    name(en_US = "Recursive"),
    description(en_US = "Include descendants. Defaults to false.")
)]
async fn folder_delete(
    args: &[Argument],
    ctx: &mut ValueStore,
    _run: &mut ThunkRunner<'_>,
) -> Signal {
    execute(args, ctx, |a| {
        Ok(Op::DeleteFolder {
            path: a.path(0)?,
            recursive: a.recursive()?,
        })
    })
    .await
}

#[cfg(test)]
mod tests;
