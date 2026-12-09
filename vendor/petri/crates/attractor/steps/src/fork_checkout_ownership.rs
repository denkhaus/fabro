//! Fork (denkhaus/work#2032): checkout archives carry no ownership.
//!
//! The engine packs a run's checkout on the host as the server-side
//! user (the platform worktree's owner) and the sandbox extracts the
//! archive as ITS user (root in the Docker provider). GNU `tar` run by
//! root preserves the archive's uid/gid by default, so `/workspace/.git`
//! used to arrive owned by the packing user, and libgit2 (git2, behind
//! `fabro validate`'s worktree discovery) applies its own ownership
//! check and refuses `repository path is not owned by current user` —
//! reddening whole quality gates over an environment defect.
//!
//! This module owns the fork's fix at the source: every archive entry
//! the checkout packs carries uid/gid 0 and no user/group name, so
//! extraction by ANY user lands that user's own ownership — root
//! extracts root-owned (its own), a non-root user cannot chown at all
//! and keeps its own. Mode bits and mtimes still survive, as the
//! GitHub-Actions-style delivery promises; only ownership is
//! normalized. The `safe.directory` image bridge stays as
//! belt-and-braces for environments whose archives predate this fix.

use std::fs::{self, File};
use std::io::{self, empty};
use std::path::Path;

use tar::{Builder, EntryType, Header};

/// Append every entry under `dir` at `prefix` with the ownership
/// stripped, so the archive's root is the clone's root itself and
/// `tar -x -C <workspace>` lands the files there owned by whoever
/// extracts them. `files` counts the non-directory entries packed.
pub fn append_dir<W: io::Write>(
    builder: &mut Builder<W>,
    dir: &Path,
    prefix: &Path,
    files: &mut usize,
) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let name = prefix.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let metadata = fs::metadata(&path)?;
            let mut header = Header::new_gnu();
            header.set_entry_type(EntryType::Directory);
            header.set_size(0);
            header.set_mode(permission_mode(&metadata));
            header.set_mtime(metadata_mtime(&metadata));
            set_no_owner(&mut header);
            builder.append_data(&mut header, &name, empty())?;
            append_dir(builder, &path, &name, files)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            let metadata = fs::symlink_metadata(&path)?;
            let mut header = Header::new_gnu();
            header.set_entry_type(EntryType::Symlink);
            header.set_size(0);
            header.set_mode(permission_mode(&metadata));
            set_no_owner(&mut header);
            header.set_link_name(&target)?;
            builder.append_data(&mut header, &name, empty())?;
            *files += 1;
        } else {
            let metadata = fs::metadata(&path)?;
            let mut file = File::open(&path)?;
            let mut header = Header::new_gnu();
            header.set_size(metadata.len());
            header.set_mode(permission_mode(&metadata));
            header.set_mtime(metadata_mtime(&metadata));
            set_no_owner(&mut header);
            builder.append_data(&mut header, &name, &mut file)?;
            *files += 1;
        }
    }
    Ok(())
}

/// Write the owner fields as an EXPLICIT none: uid/gid 0 encoded the
/// standard way (a zeroed field does not parse back — the octal reader
/// rejects an empty field), and no user or group name. Root extracts
/// the entries as root; any other user keeps its own ownership because
/// it cannot chown at all.
fn set_no_owner(header: &mut Header) {
    header.set_uid(0);
    header.set_gid(0);
}

/// The entry's permission bits: the platform mode on Unix, the
/// conventional defaults elsewhere (the fork's runs extract on Unix
/// sandboxes; a non-Unix packer still produces a usable archive).
#[cfg(unix)]
fn permission_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn permission_mode(_metadata: &fs::Metadata) -> u32 {
    0o644
}

/// The entry's mtime as the non-negative seconds `tar` headers carry.
/// A packer-side timestamp before the epoch (or one the filesystem
/// could not report) lands as 0 rather than wrapping.
fn metadata_mtime(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
