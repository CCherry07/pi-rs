use std::fs::{File, Metadata, OpenOptions, Permissions};
use std::io::{self, Write};
use std::path::Path;
use std::time::SystemTime;

/// One shared journal writer. Reading a store does not acquire write access.
pub(super) struct JournalWriter {
    file: Option<File>,
    identity: same_file::Handle,
    stamp: FileStamp,
    pending_tail_repair: PendingTailRepair,
    retired: bool,
    #[cfg(test)]
    pub(super) append_opens: usize,
    #[cfg(test)]
    pub(super) fail_sync: bool,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    permissions: Permissions,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    owner: (u32, u32),
}

// ctime is deliberately excluded: moving the same journal away and back
// changes ctime even when its identity, contents and access mode are unchanged.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PendingTailRepair {
    None,
    AppendNewline,
    TruncateTo(u64),
}

impl FileStamp {
    fn read(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            permissions: metadata.permissions(),
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            #[cfg(unix)]
            owner: (metadata.uid(), metadata.gid()),
        }
    }
}

impl JournalWriter {
    pub(super) fn unopened(path: &Path) -> io::Result<Self> {
        Self::unopened_with_tail_repair(path, PendingTailRepair::None)
    }

    pub(super) fn unopened_with_tail_repair(
        path: &Path,
        pending_tail_repair: PendingTailRepair,
    ) -> io::Result<Self> {
        Ok(Self::new(
            None,
            same_file::Handle::from_path(path)?,
            &std::fs::metadata(path)?,
            pending_tail_repair,
        ))
    }

    /// The supplied file must have been opened in append mode.
    pub(super) fn created(file: File) -> io::Result<Self> {
        let identity = same_file::Handle::from_file(file.try_clone()?)?;
        let metadata = file.metadata()?;
        Ok(Self::new(
            Some(file),
            identity,
            &metadata,
            PendingTailRepair::None,
        ))
    }

    /// Constructs the writer from the create-only staging handle after proving
    /// it is the same filesystem object retained by publication ownership.
    pub(super) fn created_with_identity_and_tail_repair(
        file: File,
        expected: &same_file::Handle,
        pending_tail_repair: PendingTailRepair,
    ) -> io::Result<Self> {
        let identity = same_file::Handle::from_file(file.try_clone()?)?;
        if identity != *expected {
            return Err(changed_file());
        }
        let metadata = file.metadata()?;
        Ok(Self::new(
            Some(file),
            identity,
            &metadata,
            pending_tail_repair,
        ))
    }

    fn new(
        file: Option<File>,
        identity: same_file::Handle,
        metadata: &Metadata,
        pending_tail_repair: PendingTailRepair,
    ) -> Self {
        Self {
            file,
            identity,
            stamp: FileStamp::read(metadata),
            pending_tail_repair,
            retired: false,
            #[cfg(test)]
            append_opens: 0,
            #[cfg(test)]
            fail_sync: false,
        }
    }

    pub(super) fn retire(&mut self) {
        self.file = None;
        self.retired = true;
    }

    pub(super) fn validate_staged_identity(
        &self,
        path: &Path,
        expected: &same_file::Handle,
    ) -> io::Result<()> {
        if self.retired
            || self.identity != *expected
            || FileStamp::read(&std::fs::metadata(path)?) != self.stamp
            || !path_has_expected_identity(expected, path)?
            || self
                .file
                .as_ref()
                .is_some_and(|file| !file_has_expected_identity(expected, file).unwrap_or(false))
        {
            return Err(changed_file());
        }
        Ok(())
    }

    pub(super) fn append(&mut self, path: &Path, encoded: &[u8]) -> io::Result<()> {
        if self.retired {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "session journal writer is permanently closed",
            ));
        }
        let result = self.append_checked(path, encoded);
        if result.is_err() {
            // A failed write/sync may have left a prefix on disk. Never retry
            // that batch internally or keep using an unchecked descriptor.
            self.file = None;
        }
        result
    }

    fn append_checked(&mut self, path: &Path, encoded: &[u8]) -> io::Result<()> {
        if FileStamp::read(&std::fs::metadata(path)?) != self.stamp
            || !path_has_expected_identity(&self.identity, path)?
        {
            return Err(changed_file());
        }

        if let PendingTailRepair::TruncateTo(valid_len) = self.pending_tail_repair {
            // An append-only Windows handle need not carry FILE_WRITE_DATA and
            // can reject SetEndOfFile. Repair through a separately verified
            // truncate-capable handle before acquiring append access.
            self.file = None;
            let repair_file = OpenOptions::new().write(true).open(path)?;
            if FileStamp::read(&repair_file.metadata()?) != self.stamp
                || !file_has_expected_identity(&self.identity, &repair_file)?
            {
                return Err(changed_file());
            }
            repair_file.set_len(valid_len)?;
            repair_file.sync_data()?;
            let repaired = FileStamp::read(&repair_file.metadata()?);
            if FileStamp::read(&std::fs::metadata(path)?) != repaired
                || !path_has_expected_identity(&self.identity, path)?
            {
                return Err(changed_file());
            }
            self.stamp = repaired;
            self.pending_tail_repair = PendingTailRepair::None;
        }

        // Non-Unix append descriptors are reopened for every mutation, but
        // the retained same-file handle still proves they identify the store
        // that was prepared rather than a pathname replacement.
        #[cfg(not(unix))]
        {
            self.file = None;
        }
        if self.file.is_none() {
            let file = OpenOptions::new().append(true).open(path)?;
            #[cfg(test)]
            {
                self.append_opens += 1;
            }
            if FileStamp::read(&file.metadata()?) != self.stamp
                || !file_has_expected_identity(&self.identity, &file)?
            {
                return Err(changed_file());
            }
            self.file = Some(file);
        }

        let file = self.file.as_mut().expect("journal writer was opened");
        match self.pending_tail_repair {
            PendingTailRepair::None => {}
            PendingTailRepair::AppendNewline => file.write_all(b"\n")?,
            PendingTailRepair::TruncateTo(_) => {
                unreachable!("torn-tail repair completed before append access")
            }
        }
        if self.pending_tail_repair != PendingTailRepair::None {
            self.pending_tail_repair = PendingTailRepair::None;
            let repaired = FileStamp::read(&file.metadata()?);
            if FileStamp::read(&std::fs::metadata(path)?) != repaired
                || !path_has_expected_identity(&self.identity, path)?
            {
                return Err(changed_file());
            }
            self.stamp = repaired;
            file.sync_data()?;
        }
        file.write_all(encoded)?;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_sync) {
            return Err(io::Error::other("injected journal sync failure"));
        }
        file.sync_data()?;
        let next = FileStamp::read(&file.metadata()?);
        if next.len != self.stamp.len.saturating_add(encoded.len() as u64)
            || FileStamp::read(&std::fs::metadata(path)?) != next
            || !path_has_expected_identity(&self.identity, path)?
        {
            return Err(changed_file());
        }
        self.stamp = next;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn has_handle(&self) -> bool {
        self.file.is_some()
    }
}

fn file_has_expected_identity(expected: &same_file::Handle, file: &File) -> io::Result<bool> {
    Ok(same_file::Handle::from_file(file.try_clone()?)? == *expected)
}

fn path_has_expected_identity(expected: &same_file::Handle, path: &Path) -> io::Result<bool> {
    Ok(same_file::Handle::from_path(path)? == *expected)
}

fn changed_file() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "session journal changed outside this store; reopen it before appending",
    )
}
