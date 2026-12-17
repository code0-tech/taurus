//! File standard-library handlers.
//!
//! `FILE<M>` is a storage reference: a struct
//! `{ id: NUMBER; fileName: TEXT; contentType: M; size: NUMBER; checksum: TEXT; expiresAt?: NUMBER }`
//! where `id` is the database id of the stored file (not content, not a URL), `size` is in bytes
//! and `expiresAt` is epoch milliseconds. The metadata is a snapshot taken when the file was
//! committed. Metadata getters read that snapshot. Storage operations resolve
//! the ID through Aquila using the current flow's project and execution.

mod storage;

use crate::handler::argument::Argument;
use crate::handler::macros::args;
use crate::runtime::execution::value_store::ValueStore;
use crate::types::signal::Signal;
use crate::value::{number_to_i64_lossy, value_from_i64};
use tucana::shared::{Struct, value::Kind};

taurus_macros::module! {
    identifier = "taurus-file",
    name(en_US = "Files"),
    description(en_US = "Read and manage project files and folders."),
    documentation = "Project storage operations and metadata for stored file references.",
    author = "CodeZero",
    icon = "tabler:file",
    version = "0.0.33",
}

taurus_macros::data_type! {
    identifier = "FILE",
    module = "taurus-file",
    name(en_US = "File"),
    display_message(en_US = "File"),
    alias(en_US = "file;document;blob;attachment;binary"),
    generic_keys = ["M extends TEXT"],
    type_string = "{ id: NUMBER; fileName: TEXT; contentType: M; size: NUMBER; checksum: TEXT; expiresAt?: NUMBER }",
    linked_data_type_identifiers = ["NUMBER", "TEXT"],
}

#[taurus_macros::runtime_function(
    identifier = "std::file::size",
    module = "taurus-file",
    signature = "<M extends TEXT>(file: FILE<M>): NUMBER",
    name(en_US = "File Size"),
    description(en_US = "Returns the size of the given file in bytes."),
    display_message(en_US = "Size of ${file}"),
    alias(en_US = "size;file;bytes;length;document;blob;std"),
    display_icon = "tabler:file",
    linked_data_type_identifiers = ["FILE", "NUMBER", "TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "The file whose size in bytes is to be returned.")
)]
fn size(
    args: &[Argument],
    _ctx: &mut ValueStore,
    _run: &mut crate::handler::registry::ThunkRunner<'_>,
) -> Signal {
    args!(args => file: Struct);

    // `throwsError: false` -- a missing/malformed `size` field reports 0.
    let byte_len = match file.fields.get("size").and_then(|v| v.kind.as_ref()) {
        Some(Kind::NumberValue(n)) => number_to_i64_lossy(n).unwrap_or(0),
        _ => 0,
    };

    Signal::Success(value_from_i64(byte_len))
}

fn text_field(file: &Struct, field: &str) -> Signal {
    let value = match file.fields.get(field).and_then(|v| v.kind.as_ref()) {
        Some(Kind::StringValue(value)) => value.clone(),
        _ => String::new(),
    };
    Signal::Success(tucana::shared::Value {
        kind: Some(Kind::StringValue(value)),
    })
}

#[taurus_macros::runtime_function(
    identifier = "std::file::name",
    module = "taurus-file",
    signature = "<M extends TEXT>(file: FILE<M>): TEXT",
    name(en_US = "File Name"),
    description(en_US = "Returns the name stored in the file reference, including its extension."),
    display_message(en_US = "Name of ${file}"),
    alias(en_US = "name;file;filename;document;std"),
    display_icon = "tabler:file",
    linked_data_type_identifiers = ["FILE", "TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "The file reference to read.")
)]
fn name(
    args: &[Argument],
    _ctx: &mut ValueStore,
    _run: &mut crate::handler::registry::ThunkRunner<'_>,
) -> Signal {
    args!(args => file: Struct);
    text_field(&file, "fileName")
}

#[taurus_macros::runtime_function(
    identifier = "std::file::content_type",
    module = "taurus-file",
    signature = "<M extends TEXT>(file: FILE<M>): M",
    name(en_US = "File Content Type"),
    description(en_US = "Returns the media type stored in the file reference."),
    display_message(en_US = "Content type of ${file}"),
    alias(en_US = "type;mime;media;file;content_type;std"),
    display_icon = "tabler:file",
    linked_data_type_identifiers = ["FILE", "TEXT"],
)]
#[parameter(
    runtime_name = "file",
    name(en_US = "File"),
    description(en_US = "The file reference to read.")
)]
fn content_type(
    args: &[Argument],
    _ctx: &mut ValueStore,
    _run: &mut crate::handler::registry::ThunkRunner<'_>,
) -> Signal {
    args!(args => file: Struct);
    text_field(&file, "contentType")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tucana::shared::Value;

    struct DummyRun;
    impl crate::handler::registry::AsyncThunkRunner for DummyRun {
        fn run_thunk<'a>(
            &'a mut self,
            _: &'a crate::handler::argument::Thunk,
            _: &'a mut ValueStore,
        ) -> crate::handler::registry::HandlerFuture<'a> {
            Box::pin(async {
                Signal::Success(Value {
                    kind: Some(Kind::NullValue(0)),
                })
            })
        }
    }
    #[allow(non_upper_case_globals)]
    const dummy_run: DummyRun = DummyRun;

    fn expect_num(sig: Signal) -> i64 {
        match sig {
            Signal::Success(Value {
                kind: Some(Kind::NumberValue(n)),
            }) => number_to_i64_lossy(&n).unwrap_or_default(),
            other => panic!("Expected NumberValue, got {:?}", other),
        }
    }

    fn file_value(content_type: &str, size: Option<i64>) -> Argument {
        let mut fields = HashMap::new();
        let mut put = |k: &str, v: Value| {
            fields.insert(k.to_string(), v);
        };
        let string = |v: &str| Value {
            kind: Some(Kind::StringValue(v.to_string())),
        };
        put("id", value_from_i64(123));
        put("fileName", string("a.txt"));
        put("contentType", string(content_type));
        put("checksum", string("sha256:abc"));
        put("expiresAt", value_from_i64(1_800_000_000_000));
        if let Some(size) = size {
            put("size", value_from_i64(size));
        }
        Argument::Eval(Value {
            kind: Some(Kind::StructValue(Struct { fields })),
        })
    }

    fn expect_text(signal: Signal) -> String {
        match signal {
            Signal::Success(Value {
                kind: Some(Kind::StringValue(value)),
            }) => value,
            other => panic!("Expected StringValue, got {:?}", other),
        }
    }

    #[test]
    fn metadata_getters_read_the_file_snapshot() {
        let mut ctx = ValueStore::default();
        let mut run = dummy_run;
        let args = [file_value("text/plain; charset=utf-8", Some(11))];
        assert_eq!(expect_text(name(&args, &mut ctx, &mut run)), "a.txt");
        assert_eq!(
            expect_text(content_type(&args, &mut ctx, &mut run)),
            "text/plain; charset=utf-8"
        );
    }

    #[test]
    fn malformed_text_metadata_returns_empty_text() {
        let file = Struct {
            fields: HashMap::from([("contentType".to_owned(), value_from_i64(42))]),
        };
        assert_eq!(expect_text(text_field(&file, "fileName")), "");
        assert_eq!(expect_text(text_field(&file, "contentType")), "");
    }

    #[test]
    fn test_size_reads_size_field() {
        let mut ctx = ValueStore::default();
        let mut run = dummy_run;
        assert_eq!(
            expect_num(size(
                &[file_value("text/plain", Some(11))],
                &mut ctx,
                &mut run
            )),
            11
        );
    }

    #[test]
    fn test_size_returns_zero_when_size_missing() {
        let mut ctx = ValueStore::default();
        let mut run = dummy_run;
        assert_eq!(
            expect_num(size(&[file_value("text/plain", None)], &mut ctx, &mut run)),
            0
        );

        let mut run = dummy_run;
        let empty_struct = Argument::Eval(Value {
            kind: Some(Kind::StructValue(Struct {
                fields: HashMap::new(),
            })),
        });
        assert_eq!(expect_num(size(&[empty_struct], &mut ctx, &mut run)), 0);
    }
}
