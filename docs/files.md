---
title: Project files and folders
description: Use Taurus built-ins to create, read, copy and organize project files.
---

# Project files and folders

Open **Files** in the function picker. These functions ship in the `taurus-file` standard library.
They operate on the same project tree as Sculptor. No Files action, provider account or extra
workflow credential is required.

## Try it

1. Choose **Create file**. Enter `Ready for review` and the path `/Drafts/brief.txt`.
2. Connect its output to **Copy file**. Use `/Exports/brief.txt` as the destination and `rename`
   for conflicts. Missing parent folders are created automatically.
3. Connect the copy to **Get file path**. Run the workflow, open the execution and inspect the
   resulting file. Run again to keep a numbered copy.

For a provider workflow, connect S3 **Download file**’s `File` field to **Copy file**.
The returned reference can be passed directly to Slack or included in an SMTP attachments list.

## Functions

| Function | Behavior |
| --- | --- |
| `std::file::name`, `std::file::size`, `std::file::content_type` | Read the name, byte count or MIME type saved in a file reference. These work offline. |
| `std::file::create` | Save UTF-8 text at a project path. The default content type is `application/json` for paths ending in `.json` (case-insensitive) and `text/plain; charset=utf-8` otherwise. You can override the content type and conflict strategy. |
| `std::file::fetch_url` | Stream a public HTTP(S) resource to a project path. Omit the destination to infer the filename. Use a direct URL without embedded credentials. Private addresses and redirects are rejected. |
| `std::file::read` | Return UTF-8 text, including for JSON files. The limit is 1 MiB per file, checked against metadata and bytes received. |
| `std::file::by_path` | Look up a project file by path. Missing paths and folders return null. |
| `std::file::path` | Retrieve the current absolute path using the file ID. |
| `std::file::exists` | Check a file or folder path. The root exists even when empty. |
| `std::file::url` | Issue a temporary download URL. Anyone with the URL can use it until expiry. Protect execution history and avoid copying links into logs. |
| `std::file::move`, `std::file::rename` | Change location or name while keeping the ID. Rename accepts a single filename. |
| `std::file::copy` | Stream the source into a new stored file with an independent ID. |
| `std::file::delete` | Delete the selected project file. Other references to that ID stop resolving. |
| `std::folder::create` | Create a folder and missing parents. Return the folder path. |
| `std::folder::list_files` | Return a list of file references. Choose recursive traversal or a filename glob such as `*.pdf`. |
| `std::folder::list` | Return child folder paths. Enable recursive traversal to include descendants. |
| `std::folder::move` | Move or rename a folder together with its contents. |
| `std::folder::delete` | Delete an empty folder by default. Setting `recursive` to true removes the subtree. The result is the number of files removed. |

Paths are relative to the project root. A trailing `/` selects a destination folder. Listing uses
`/` for the root and refuses results over 10,000 entries. Narrow the path or file pattern when needed.

For file creation the default conflict strategy is `rename`. For move, rename and copy it is `fail`.
Choose `rename` to keep both versions under distinct names, `fail` to stop on conflict, or `replace`
to remove the previous file and invalidate its references.

## Runtime and authorization

A `FILE` carries `id`, `fileName`, `contentType`, `size`, `checksum` and optional `expiresAt` in epoch
milliseconds. These fields are a metadata snapshot. Current paths and bytes are resolved by ID.
A caller cannot select a different project by editing the reference.

In dynamic mode Taurus reuses its Aquila channel and signs each file request with its own runtime
identity. The engine supplies the project and top-level execution ID, including during subflows.
The existing `ActionFileService` validates callers. Sagittarius checks project access and expiry.
The runtime transfers content through signed HTTP URLs. Copies and URL imports are streamed.
Static and manually constructed engines without a file service can still inspect metadata.
Storage operations in such engines return `T-STD-00004`.

## Build and verification

Use the same file-enabled Tucana package as Aquila. Until that package is published, supply a
Cargo patch pointing at the generated Rust crate. From the Taurus checkout with the local branch
layout, run the following commands.

```sh
protocol="$(cd ../.local/tucana-1.2.0/build/rust && pwd)"
cargo test --workspace --locked --config "patch.crates-io.tucana.path='$protocol'"
cargo build --bin taurus --locked --config "patch.crates-io.tucana.path='$protocol'"
```

Run the ignored provider tests against a dedicated NATS server with `NATS_URL` and
`-- --include-ignored`. Once the protocol is published, regenerate the registry lockfiles and
remove the development patch. Deploy Sagittarius and the gateway, then Aquila, then Taurus.
Confirm all 19 definitions are present before migrating prototype flows. If upgrading a preview,
rebind each old node and parameter to the Taurus definitions, validate, and run a copy before
retiring the old service. The Centaurus migration guide lists the identifier mappings.
