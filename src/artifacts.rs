//! Staging and verification of approved model directories on Linux.
//!
//! The storage root and its owner are administrator configuration. Verification
//! cannot prevent the trusted storage owner from changing files later.
use crate::{
    domain::{FileRole, Format, Model, Source},
    orchestration::ApprovalPolicy,
};
use nix::{
    fcntl::{OFlag, open, openat},
    sys::stat::Mode,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Ask a blocking worker to stop when its async owner is dropped.
pub(crate) struct CancelOnDrop(pub Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct StageGuard(PathBuf);
impl Drop for StageGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A private unpublished revision. Dropping it removes only its own staging
/// directory. The storage owner is trusted not to mutate it concurrently.
pub(crate) struct ImportStage {
    path: PathBuf,
    parent: PathBuf,
    target: PathBuf,
    _guard: StageGuard,
}

impl ImportStage {
    pub(crate) fn new(
        policy: &ApprovalPolicy,
        model: &Model,
        store: &Path,
        owner_uid: u32,
    ) -> Result<Self, &'static str> {
        policy.authorize_model(model)?;
        if !model.valid() {
            return Err("invalid_model");
        }
        validate_layout(model)?;
        if nix::unistd::geteuid().as_raw() != owner_uid
            || !store.is_absolute()
            || store.canonicalize().ok().as_deref() != Some(store)
        {
            return Err("invalid_artifact_root");
        }
        let store_dir = open(
            store,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| "artifact_open_failed")?;
        if !private_metadata(&File::from(store_dir), owner_uid)?.is_dir() {
            return Err("invalid_artifact_root");
        }
        let models = store.join("models");
        ensure_private_directory(&models, owner_uid)?;
        let parent = models.join(&model.reference.id);
        ensure_private_directory(&parent, owner_uid)?;
        let path = parent.join(format!(
            ".import-{}",
            crate::random().map_err(|_| "artifact_import_failed")?
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| "artifact_import_failed")?;
        let target = parent.join(&model.reference.revision);
        Ok(Self {
            _guard: StageGuard(path.clone()),
            path,
            parent,
            target,
        })
    }

    pub(crate) fn file(&self, name: &str) -> Result<File, &'static str> {
        if !crate::domain::relative(name) {
            return Err("invalid_model");
        }
        let destination = self.path.join(name);
        if let Some(parent) = destination.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|_| "artifact_import_failed")?;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)
            .map_err(|_| "artifact_import_failed")
    }

    pub(crate) fn publish(
        self,
        policy: &ApprovalPolicy,
        model: &Model,
        owner_uid: u32,
        cancelled: &AtomicBool,
    ) -> Result<PathBuf, &'static str> {
        verify_with_cancel(policy, model, &self.path, owner_uid, cancelled)?;
        if cancelled.load(Ordering::Acquire) {
            return Err("artifact_import_cancelled");
        }
        let parent_fd = open(
            &self.parent,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| "artifact_open_failed")?;
        let stage_name = self.path.file_name().ok_or("artifact_import_failed")?;
        match rustix::fs::renameat_with(
            &parent_fd,
            stage_name,
            &parent_fd,
            model.reference.revision.as_str(),
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {
                verify_with_cancel(policy, model, &self.target, owner_uid, cancelled)?
            }
            Err(_) => return Err("artifact_import_failed"),
        }
        File::from(parent_fd)
            .sync_all()
            .map_err(|_| "artifact_import_failed")?;
        Ok(self.target.clone())
    }
}

/// Unpublish one approved revision before reclaiming its files. The driver
/// keeps the claim idle, and the administrator owns the private storage tree.
pub fn delete_model(
    policy: &ApprovalPolicy,
    model: &Model,
    store: &Path,
    owner_uid: u32,
) -> Result<(), &'static str> {
    policy.authorize_model(model)?;
    if !model.valid()
        || nix::unistd::geteuid().as_raw() != owner_uid
        || !store.is_absolute()
        || store.canonicalize().ok().as_deref() != Some(store)
    {
        return Err("invalid_artifact_root");
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let root = File::from(open(store, flags, Mode::empty()).map_err(|_| "artifact_open_failed")?);
    private_metadata(&root, owner_uid)?;
    let directory = |parent: &File, name: &str| match openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => {
            let dir = File::from(fd);
            private_metadata(&dir, owner_uid)?;
            Ok(Some(dir))
        }
        Err(nix::errno::Errno::ENOENT) => Ok(None),
        Err(_) => Err("artifact_open_failed"),
    };
    let Some(models) = directory(&root, "models")? else {
        return Ok(());
    };
    let Some(parent) = directory(&models, &model.reference.id)? else {
        return Ok(());
    };
    let revision = &model.reference.revision;
    let pending = format!(".delete-{revision}");
    let pending_path = store
        .join("models")
        .join(&model.reference.id)
        .join(&pending);
    let remove_pending =
        || std::fs::remove_dir_all(&pending_path).map_err(|_| "artifact_delete_cleanup_failed");
    if directory(&parent, &pending)?.is_some() {
        remove_pending()?;
    }
    if directory(&parent, revision)?.is_some() {
        rustix::fs::renameat_with(
            &parent,
            revision.as_str(),
            &parent,
            pending.as_str(),
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(|_| "artifact_delete_failed")?;
        parent
            .sync_all()
            .map_err(|_| "artifact_delete_cleanup_failed")?;
        remove_pending()?;
    }
    parent
        .sync_all()
        .map_err(|_| "artifact_delete_cleanup_failed")
}

/// Copy an approved offline model into a private staging directory, verify it,
/// and publish it without replacing an existing revision. The source and store
/// roots are administrator configuration, never browser-provided paths.
/// Run on a blocking worker. The trusted storage owner must prevent concurrent
/// modification after verification; cancellation is checked between chunks.
pub fn import_offline(
    policy: &ApprovalPolicy,
    model: &Model,
    source: &Path,
    store: &Path,
    owner_uid: u32,
    cancelled: &AtomicBool,
) -> Result<PathBuf, &'static str> {
    policy.authorize_model(model)?;
    if !model.valid() || model.source != Source::Offline {
        return Err("unsupported_import_source");
    }
    if !source.is_absolute() || source.canonicalize().ok().as_deref() != Some(source) {
        return Err("invalid_artifact_root");
    }
    let source_dir = open(
        source,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "artifact_open_failed")?;
    let stage = ImportStage::new(policy, model, store, owner_uid)?;
    for expected in &model.files {
        if cancelled.load(Ordering::Acquire) {
            return Err("artifact_import_cancelled");
        }
        let mut input = open_source_file(&source_dir, &expected.path)?;
        let before = input.metadata().map_err(|_| "artifact_open_failed")?;
        if !before.is_file() || before.len() != expected.bytes {
            return Err("artifact_size_or_type_mismatch");
        }
        let mut output = stage.file(&expected.path)?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0; 1024 * 1024];
        let mut total = 0u64;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err("artifact_import_cancelled");
            }
            let n = input
                .read(&mut buffer)
                .map_err(|_| "artifact_read_failed")?;
            if n == 0 {
                break;
            }
            total = total
                .checked_add(n as u64)
                .ok_or("artifact_size_or_type_mismatch")?;
            if total > expected.bytes {
                return Err("artifact_size_or_type_mismatch");
            }
            digest.update(&buffer[..n]);
            output
                .write_all(&buffer[..n])
                .map_err(|_| "artifact_import_failed")?;
        }
        let after = input.metadata().map_err(|_| "artifact_open_failed")?;
        if total != expected.bytes
            || hex::encode(digest.finalize()) != expected.digest
            || before.ino() != after.ino()
            || before.dev() != after.dev()
            || before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Err("artifact_digest_or_metadata_mismatch");
        }
        output.sync_all().map_err(|_| "artifact_import_failed")?;
    }
    stage.publish(policy, model, owner_uid, cancelled)
}

fn ensure_private_directory(path: &Path, owner_uid: u32) -> Result<(), &'static str> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("artifact_import_failed"),
    }
    let fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "artifact_open_failed")?;
    if !private_metadata(&File::from(fd), owner_uid)?.is_dir() {
        return Err("artifact_unsafe_permissions");
    }
    Ok(())
}

fn open_source_file(root: &OwnedFd, name: &str) -> Result<File, &'static str> {
    let parts: Vec<_> = name.split('/').collect();
    let mut dir = root.try_clone().map_err(|_| "artifact_open_failed")?;
    for part in &parts[..parts.len() - 1] {
        dir = openat(
            &dir,
            *part,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| "artifact_open_failed")?;
    }
    let fd = openat(
        &dir,
        parts[parts.len() - 1],
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "artifact_open_failed")?;
    Ok(File::from(fd))
}

/// Verify an exact approved directory inventory, without following symlinks.
/// Run this blocking function on a worker thread. The administrator must ensure
/// the verified storage cannot be modified between verification and runtime use.
pub fn verify_approved_files(
    policy: &ApprovalPolicy,
    model: &Model,
    root: &Path,
    owner_uid: u32,
) -> Result<(), &'static str> {
    verify_with_cancel(policy, model, root, owner_uid, &AtomicBool::new(false))
}

pub(crate) fn verify_with_cancel(
    policy: &ApprovalPolicy,
    model: &Model,
    root: &Path,
    owner_uid: u32,
    cancelled: &AtomicBool,
) -> Result<(), &'static str> {
    policy.authorize_model(model)?;
    validate_layout(model)?;
    if !model.valid() || !root.is_absolute() || root.canonicalize().ok().as_deref() != Some(root) {
        return Err("invalid_artifact_root");
    }
    let dir = open(
        root,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "artifact_open_failed")?;
    let files: BTreeMap<_, _> = model
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut directories = BTreeSet::new();
    for name in files.keys() {
        for (index, _) in name.match_indices('/') {
            directories.insert(&name[..index]);
        }
    }
    let mut found = BTreeSet::new();
    let mut metadata = (model.format == Format::HfSnapshot).then(BTreeMap::new);
    visit(
        &dir,
        "",
        (owner_uid, cancelled),
        &files,
        &directories,
        &mut found,
        &mut metadata,
    )?;
    if found.len() != files.len() {
        return Err("artifact_incomplete");
    }
    if let Some(metadata) = metadata {
        validate_snapshot_metadata(model, &metadata)?;
    }
    Ok(())
}

pub(crate) fn qwen4_strata_draft(model: &Model) -> Result<bool, &'static str> {
    const REQUIRED: &[(&str, FileRole)] = &[
        ("dense.gguf", FileRole::Weights),
        ("ple.gguf", FileRole::Weights),
        ("expert-profile.bin", FileRole::Config),
        ("pack/dense.bin", FileRole::Weights),
        ("pack/index.txt", FileRole::Config),
        ("pack/native_experts.txt", FileRole::Config),
        ("pack/tokenizer/vocab.json", FileRole::Tokenizer),
        ("pack/tokenizer/merges.txt", FileRole::Tokenizer),
        ("pack/tokenizer/token_type.json", FileRole::Tokenizer),
        ("pack/tokenizer/tokenizer.json", FileRole::Tokenizer),
        ("pack/tokenizer/chat_template.jinja", FileRole::Tokenizer),
    ];
    const DRAFT: &[&str] = &[
        "draft/dense.bin",
        "draft/dense.txt",
        "draft/experts.bin",
        "draft/experts.txt",
    ];
    let draft = model.files.iter().any(|file| file.role == FileRole::Draft);
    let matches_file = |path: &str, role: &FileRole| {
        model
            .files
            .iter()
            .any(|file| file.path == path && &file.role == role)
    };
    if model.format != Format::StrataQwen4PackV1
        || model.source != Source::Offline
        || model.files.len() != REQUIRED.len() + if draft { DRAFT.len() } else { 0 }
        || !REQUIRED.iter().all(|(path, role)| matches_file(path, role))
        || (draft
            && !DRAFT
                .iter()
                .all(|path| matches_file(path, &FileRole::Draft)))
    {
        return Err("unsupported_strata_qwen4_layout");
    }
    Ok(draft)
}

pub(crate) fn flash_next_strata_layout(model: &Model) -> Result<(&str, bool), &'static str> {
    const REQUIRED: &[(&str, FileRole)] = &[
        ("pack/dense.bin", FileRole::Weights),
        ("pack/index.txt", FileRole::Config),
        ("pack/native_experts.txt", FileRole::Config),
        ("pack/tokenizer/vocab.json", FileRole::Tokenizer),
        ("pack/tokenizer/merges.txt", FileRole::Tokenizer),
        ("pack/tokenizer/token_type.json", FileRole::Tokenizer),
        ("pack/tokenizer/tokenizer.json", FileRole::Tokenizer),
        ("pack/tokenizer/chat_template.jinja", FileRole::Tokenizer),
    ];
    const DRAFT: &[&str] = &["draft/dense.bin", "draft/dense.txt", "draft/experts.bin"];
    let mut ggufs: Vec<_> = model
        .files
        .iter()
        .filter_map(|file| {
            (file.role == FileRole::Weights
                && !file.path.contains('/')
                && file.path.ends_with(".gguf"))
            .then_some(file.path.as_str())
        })
        .collect();
    ggufs.sort_unstable();
    let draft = model.files.iter().any(|file| file.role == FileRole::Draft);
    let has = |path: &str, role: &FileRole| {
        model
            .files
            .iter()
            .any(|file| file.path == path && &file.role == role)
    };
    let allowed = |file: &crate::domain::ArtifactFile| {
        ggufs.binary_search(&file.path.as_str()).is_ok()
            || REQUIRED
                .iter()
                .any(|(path, role)| *path == file.path && role == &file.role)
            || matches!(
                (file.path.as_str(), &file.role),
                ("pack/hadamard.txt", FileRole::Config)
                    | (
                        "draft/draft_vocab.bin" | "draft/experts.txt",
                        FileRole::Draft
                    )
            )
            || (file.role == FileRole::Draft && DRAFT.contains(&file.path.as_str()))
    };
    if model.format != Format::StrataFlashNextPackV1
        || model.source != Source::Offline
        || !crate::hub::complete_gguf_paths(&ggufs)
        || !REQUIRED.iter().all(|(path, role)| has(path, role))
        || (draft && !DRAFT.iter().all(|path| has(path, &FileRole::Draft)))
        || !model.files.iter().all(allowed)
    {
        return Err("unsupported_strata_flash_next_layout");
    }
    Ok((ggufs[0], draft))
}

pub(crate) fn validate_layout(model: &Model) -> Result<(), &'static str> {
    let names: BTreeSet<_> = model.files.iter().map(|file| file.path.as_str()).collect();
    match model.format {
        Format::HfSnapshot => {
            if !names.contains("config.json")
                || !names.contains("tokenizer_config.json")
                || !(names.contains("tokenizer.json")
                    || names.contains("tokenizer.model")
                    || (names.contains("vocab.json") && names.contains("merges.txt")))
            {
                return Err("unsupported_snapshot_layout");
            }
            for file in &model.files {
                let ext = Path::new(&file.path)
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if file.path.contains('/')
                    || match file.role {
                        FileRole::Weights => ext != "safetensors",
                        FileRole::Config | FileRole::Tokenizer | FileRole::Vision => {
                            !["json", "txt", "model", "tiktoken"].contains(&ext)
                        }
                        FileRole::Draft => true,
                    }
                {
                    return Err("unsupported_snapshot_layout");
                }
            }
            if model
                .files
                .iter()
                .filter(|f| f.role == FileRole::Weights)
                .count()
                > 1
                && !names.contains("model.safetensors.index.json")
            {
                return Err("unsupported_snapshot_layout");
            }
        }
        Format::StrataPack => {
            const REQUIRED: &[&str] = &[
                "dense.gguf",
                "ple.gguf",
                "pack/dense.bin",
                "pack/index.txt",
                "pack/experts.bin",
                "pack/native_experts.txt",
                "pack/tokenizer/vocab.json",
                "pack/tokenizer/merges.txt",
                "pack/tokenizer/token_type.json",
                "pack/tokenizer/tokenizer.json",
            ];
            if !REQUIRED.iter().all(|name| names.contains(name)) {
                return Err("unsupported_strata_layout");
            }
            for file in &model.files {
                let allowed = (REQUIRED.contains(&file.path.as_str())
                    || [
                        "embd.gguf",
                        "pack/tokenizer/chat_template.jinja",
                        "pack/hadamard.txt",
                    ]
                    .contains(&file.path.as_str()))
                    && matches!(
                        file.role,
                        FileRole::Weights | FileRole::Config | FileRole::Tokenizer
                    );
                let draft = file.role == FileRole::Draft
                    && file.path.starts_with("draft/")
                    && Path::new(&file.path)
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|e| ["bin", "txt", "json"].contains(&e));
                if !allowed && !draft {
                    return Err("unsupported_strata_layout");
                }
            }
            if names.iter().any(|name| name.starts_with("draft/"))
                && !(names.contains("draft/index.txt") && names.contains("draft/experts.bin"))
            {
                return Err("unsupported_strata_layout");
            }
        }
        Format::StrataFlashNextPackV1 => {
            flash_next_strata_layout(model)?;
        }
        Format::StrataQwen4PackV1 => {
            qwen4_strata_draft(model)?;
        }
        _ => {}
    }
    Ok(())
}

fn validate_snapshot_metadata(
    model: &Model,
    metadata: &BTreeMap<String, Vec<u8>>,
) -> Result<(), &'static str> {
    for (name, bytes) in metadata {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| "invalid_snapshot_metadata")?;
        let object = value.as_object().ok_or("invalid_snapshot_metadata")?;
        if object.contains_key("auto_map") || object.contains_key("custom_pipelines") {
            return Err("invalid_snapshot_metadata");
        }
        if name == "model.safetensors.index.json" {
            let weights: BTreeSet<_> = model
                .files
                .iter()
                .filter(|f| f.role == FileRole::Weights)
                .map(|f| f.path.as_str())
                .collect();
            let mapping = object
                .get("weight_map")
                .and_then(|v| v.as_object())
                .ok_or("invalid_snapshot_metadata")?;
            let indexed: Option<BTreeSet<_>> = mapping.values().map(|v| v.as_str()).collect();
            if indexed.as_ref() != Some(&weights) {
                return Err("invalid_snapshot_metadata");
            }
        }
    }
    Ok(())
}

fn private_metadata(file: &File, owner_uid: u32) -> Result<std::fs::Metadata, &'static str> {
    let meta = file.metadata().map_err(|_| "artifact_open_failed")?;
    if meta.uid() != owner_uid || meta.mode() & 0o022 != 0 {
        return Err("artifact_unsafe_permissions");
    }
    Ok(meta)
}

fn visit<'a>(
    dir: &OwnedFd,
    prefix: &str,
    context: (u32, &AtomicBool),
    files: &BTreeMap<&'a str, &'a crate::domain::ArtifactFile>,
    directories: &BTreeSet<&str>,
    found: &mut BTreeSet<String>,
    metadata: &mut Option<BTreeMap<String, Vec<u8>>>,
) -> Result<(), &'static str> {
    let (owner_uid, cancelled) = context;
    let directory = File::from(dir.try_clone().map_err(|_| "artifact_open_failed")?);
    if !private_metadata(&directory, owner_uid)?.is_dir() {
        return Err("artifact_open_failed");
    }
    let descriptor = format!("/proc/self/fd/{}", dir.as_raw_fd());
    for entry in std::fs::read_dir(descriptor).map_err(|_| "artifact_open_failed")? {
        if cancelled.load(Ordering::Acquire) {
            return Err("artifact_import_cancelled");
        }
        let entry = entry.map_err(|_| "artifact_open_failed")?;
        let name = entry.file_name();
        let name = name.to_str().ok_or("artifact_unexpected_entry")?;
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if directories.contains(relative.as_str()) {
            let child = openat(
                dir,
                name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| "artifact_open_failed")?;
            visit(
                &child,
                &relative,
                context,
                files,
                directories,
                found,
                metadata,
            )?;
        } else if let Some(expected) = files.get(relative.as_str()) {
            let fd = openat(
                dir,
                name,
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| "artifact_open_failed")?;
            let mut file = File::from(fd);
            let before = private_metadata(&file, owner_uid)?;
            if !before.is_file() || before.nlink() != 1 || before.len() != expected.bytes {
                return Err("artifact_size_or_type_mismatch");
            }
            let mut digest = Sha256::new();
            let capture = metadata.is_some()
                && [
                    "config.json",
                    "tokenizer_config.json",
                    "model.safetensors.index.json",
                ]
                .contains(&relative.as_str());
            if capture && expected.bytes > 4 * 1024 * 1024 {
                return Err("invalid_snapshot_metadata");
            }
            let mut contents = Vec::new();
            let mut buffer = vec![0u8; 1024 * 1024];
            let mut total = 0u64;
            loop {
                if cancelled.load(Ordering::Acquire) {
                    return Err("artifact_import_cancelled");
                }
                let count = file.read(&mut buffer).map_err(|_| "artifact_read_failed")?;
                if count == 0 {
                    break;
                }
                total = total
                    .checked_add(count as u64)
                    .ok_or("artifact_size_or_type_mismatch")?;
                if total > expected.bytes {
                    return Err("artifact_size_or_type_mismatch");
                }
                digest.update(&buffer[..count]);
                if capture {
                    contents.extend_from_slice(&buffer[..count]);
                }
            }
            let after = private_metadata(&file, owner_uid)?;
            if total != expected.bytes
                || before.ino() != after.ino()
                || before.dev() != after.dev()
                || before.len() != after.len()
                || before.mtime() != after.mtime()
                || before.mtime_nsec() != after.mtime_nsec()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
                || hex::encode(digest.finalize()) != expected.digest
            {
                return Err("artifact_digest_or_metadata_mismatch");
            }
            if capture {
                metadata
                    .as_mut()
                    .ok_or("invalid_snapshot_metadata")?
                    .insert(relative.clone(), contents);
            }
            found.insert(relative);
        } else {
            return Err("artifact_unexpected_entry");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CancelOnDrop, import_offline, validate_layout, validate_snapshot_metadata,
        verify_approved_files,
    };
    use crate::{
        domain::{ArtifactFile, FileRole, Format, Profile},
        engine::Catalog,
        orchestration::{ApprovalPolicy, ApprovedPlan},
    };
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    #[test]
    fn qwen4_pack_requires_the_approved_files_and_complete_draft() {
        let model: crate::domain::Model =
            serde_json::from_str(include_str!("../fixtures/strata-qwen4.model.json")).unwrap();
        assert!(model.valid());
        assert_eq!(super::qwen4_strata_draft(&model), Ok(true));
        let mut modified = model.clone();
        modified.files.retain(|file| file.role != FileRole::Draft);
        assert_eq!(super::qwen4_strata_draft(&modified), Ok(false));
        for path in ["expert-profile.bin", "pack/index.txt", "draft/experts.txt"] {
            let mut incomplete = model.clone();
            incomplete.files.retain(|file| file.path != path);
            assert_eq!(
                validate_layout(&incomplete),
                Err("unsupported_strata_qwen4_layout")
            );
        }
        modified = model;
        modified.format = Format::StrataPack;
        assert_eq!(validate_layout(&modified), Err("unsupported_strata_layout"));
    }

    #[tokio::test]
    async fn dropped_owner_signals_worker_while_worker_retains_lock() {
        let operation = Arc::new(tokio::sync::Mutex::new(()));
        let owned = operation.clone().lock_owned().await;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (started, wait_started) = tokio::sync::oneshot::channel();
        let (observed, wait_observed) = tokio::sync::oneshot::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            let _cancel_on_drop = CancelOnDrop(stop);
            let worker = tokio::task::spawn_blocking(move || {
                let _operation = owned;
                started.send(()).unwrap();
                while !worker_stop.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                observed.send(()).unwrap();
                wait_release.recv().unwrap();
            });
            let _ = worker.await;
        });
        wait_started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(2), wait_observed)
            .await
            .unwrap()
            .unwrap();
        assert!(operation.try_lock().is_err());
        release.send(()).unwrap();
        drop(
            tokio::time::timeout(std::time::Duration::from_secs(2), operation.lock())
                .await
                .unwrap(),
        );
    }

    #[test]
    fn offline_import_is_verified_atomic_and_cancellable() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let model = catalog.models.remove(0);
        let runtime = catalog.runtimes.remove(0);
        let profile = Profile {
            schema: 1,
            id: "fixture".into(),
            model: model.reference.clone(),
            runtime: runtime.reference.clone(),
            alias: "fixture".into(),
            settings: runtime
                .parameters
                .iter()
                .map(|(k, v)| (k.clone(), v.default))
                .collect(),
        };
        let policy = ApprovalPolicy::new(vec![ApprovedPlan {
            profile,
            model: model.clone(),
            runtime,
        }])
        .unwrap();
        let root = std::env::temp_dir().join(format!("strix-import-{}", crate::random().unwrap()));
        fs::create_dir(&root).unwrap();
        let source = root.join("source");
        let store = root.join("store");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&store).unwrap();
        let file = source.join("model.bin");
        fs::write(&file, include_bytes!("../fixtures/model.bin")).unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            import_offline(&policy, &model, &source, &store, uid, &cancelled),
            Err("artifact_import_cancelled")
        );
        let parent = store.join("models").join(&model.reference.id);
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
        cancelled.store(false, Ordering::Release);
        fs::write(&file, vec![b'x'; model.files[0].bytes as usize]).unwrap();
        assert_eq!(
            import_offline(&policy, &model, &source, &store, uid, &cancelled),
            Err("artifact_digest_or_metadata_mismatch")
        );
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
        fs::write(&file, include_bytes!("../fixtures/model.bin")).unwrap();
        let target = import_offline(&policy, &model, &source, &store, uid, &cancelled).unwrap();
        assert_eq!(
            fs::read(target.join("model.bin")).unwrap(),
            include_bytes!("../fixtures/model.bin")
        );
        assert_eq!(
            import_offline(&policy, &model, &source, &store, uid, &cancelled),
            Ok(target.clone())
        );
        fs::write(
            target.join("model.bin"),
            vec![b'x'; model.files[0].bytes as usize],
        )
        .unwrap();
        assert_eq!(
            import_offline(&policy, &model, &source, &store, uid, &cancelled),
            Err("artifact_digest_or_metadata_mismatch")
        );
        fs::remove_file(&file).unwrap();
        symlink("/etc/passwd", &file).unwrap();
        assert_eq!(
            import_offline(&policy, &model, &source, &store, uid, &cancelled),
            Err("artifact_open_failed")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_layout_and_index_require_reviewed_files() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models.remove(0);
        model.format = Format::HfSnapshot;
        model.files[0].path = "model-1.safetensors".into();
        let entry = |name: &str, role| ArtifactFile {
            path: name.into(),
            digest: "a".repeat(64),
            bytes: 1,
            role,
        };
        model.files.extend([
            entry("config.json", FileRole::Config),
            entry("tokenizer_config.json", FileRole::Config),
            entry("tokenizer.json", FileRole::Tokenizer),
            entry("model-2.safetensors", FileRole::Weights),
            entry("model.safetensors.index.json", FileRole::Config),
        ]);
        assert_eq!(validate_layout(&model), Ok(()));
        let mut metadata = BTreeMap::from([
            ("config.json".into(), br#"{}"#.to_vec()),
            ("tokenizer_config.json".into(), br#"{}"#.to_vec()),
            (
                "model.safetensors.index.json".into(),
                br#"{"weight_map":{"a":"model-1.safetensors","b":"model-2.safetensors"}}"#.to_vec(),
            ),
        ]);
        assert_eq!(validate_snapshot_metadata(&model, &metadata), Ok(()));
        metadata.insert("config.json".into(), br#"{"auto_map":{}}"#.to_vec());
        assert_eq!(
            validate_snapshot_metadata(&model, &metadata),
            Err("invalid_snapshot_metadata")
        );
        metadata.insert("config.json".into(), br#"{}"#.to_vec());
        metadata.insert(
            "model.safetensors.index.json".into(),
            br#"{"weight_map":{"x":"unreviewed.safetensors"}}"#.to_vec(),
        );
        assert_eq!(
            validate_snapshot_metadata(&model, &metadata),
            Err("invalid_snapshot_metadata")
        );
        model.files.push(entry("model.py", FileRole::Config));
        assert_eq!(validate_layout(&model), Err("unsupported_snapshot_layout"));
    }

    #[test]
    fn approved_inventory_rejects_unexpected_files_symlinks_and_changed_content() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let model = catalog.models.remove(0);
        let runtime = catalog.runtimes.remove(0);
        let profile = Profile {
            schema: 1,
            id: "fixture".into(),
            model: model.reference.clone(),
            runtime: runtime.reference.clone(),
            alias: "fixture".into(),
            settings: runtime
                .parameters
                .iter()
                .map(|(name, value)| (name.clone(), value.default))
                .collect(),
        };
        let policy = ApprovalPolicy::new(vec![ApprovedPlan {
            profile,
            model: model.clone(),
            runtime,
        }])
        .unwrap();
        let root =
            std::env::temp_dir().join(format!("strix-artifact-{}", crate::random().unwrap()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.join("model.bin");
        fs::write(&path, include_bytes!("../fixtures/model.bin")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        assert_eq!(verify_approved_files(&policy, &model, &root, uid), Ok(()));
        let mut unapproved = model.clone();
        unapproved.files[0].digest = "0".repeat(64);
        assert_eq!(
            verify_approved_files(&policy, &unapproved, &root, uid),
            Err("unapproved_model")
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o622)).unwrap();
        assert_eq!(
            verify_approved_files(&policy, &model, &root, uid),
            Err("artifact_unsafe_permissions")
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let external_link = root.with_extension("hardlink");
        fs::hard_link(&path, &external_link).unwrap();
        assert_eq!(
            verify_approved_files(&policy, &model, &root, uid),
            Err("artifact_size_or_type_mismatch")
        );
        fs::remove_file(external_link).unwrap();
        fs::write(root.join("unexpected"), b"extra").unwrap();
        assert_eq!(
            verify_approved_files(&policy, &model, &root, uid),
            Err("artifact_unexpected_entry")
        );
        fs::remove_file(root.join("unexpected")).unwrap();
        fs::remove_file(&path).unwrap();
        symlink("/etc/passwd", &path).unwrap();
        assert_eq!(
            verify_approved_files(&policy, &model, &root, uid),
            Err("artifact_open_failed")
        );
        fs::remove_file(&path).unwrap();
        fs::write(&path, vec![b'x'; model.files[0].bytes as usize]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            verify_approved_files(&policy, &model, &root, uid),
            Err("artifact_digest_or_metadata_mismatch")
        );
        fs::remove_dir_all(root).unwrap();
    }
}
