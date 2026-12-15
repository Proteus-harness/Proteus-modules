//! Skip repeated quota scans only for a cold series of new cache files.
//! Any competing writer, lost event or resource limit hands this source
//! back to the ordinary full inventory. No persistent index or worker.
use super::{CACHE_QUOTA_BYTES, is_cache_name};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::fs::{Mode, OFlags, open};
use std::{
    fs::{self, File},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
};

// One watch descriptor per published file also catches aliases created
// outside this directory. All share one queue on the last checked source.
const MAX_FILES: usize = 1024;

#[derive(Default)]
pub(super) enum ColdWrites {
    #[default]
    First,
    Counting(Burst),
    Scan,
}

impl ColdWrites {
    pub(super) fn account(
        &mut self,
        dir: &Path,
        temp: &Path,
        published: &Path,
        content: bool,
    ) -> bool {
        if !content {
            *self = Self::Scan;
            return false;
        }
        if let Self::First = self {
            *self = Burst::start(dir, published).map_or(Self::Scan, Self::Counting);
            // Preserve the initial scan and its errors even on an empty cache.
            return false;
        }
        if let Self::Counting(burst) = self {
            if burst.add(dir, published).is_some() && burst.saw_only_rename(temp, published) {
                return true;
            }
            *self = Self::Scan;
        }
        false
    }
}

pub(super) struct Burst {
    dir: File,
    queue: OwnedFd,
    directory_watch: i32,
    bytes: u64,
    files: usize,
}

impl Burst {
    fn start(dir: &Path, published: &Path) -> Option<Self> {
        let directory = File::from(
            open(
                dir,
                OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::RDONLY,
                Mode::empty(),
            )
            .ok()?,
        );
        // Local ext, Btrfs, XFS and tmpfs. Remote filesystems need scans.
        match rustix::fs::fstatfs(&directory).ok()?.f_type as u32 {
            0xef53 | 0x9123683e | 0x58465342 | 0x01021994 => {}
            _ => return None,
        }
        let pinned = format!("/proc/self/fd/{}", directory.as_raw_fd());
        let queue = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
        let directory_watch = inotify::add_watch(
            &queue,
            pinned.as_str(),
            WatchFlags::ONLYDIR
                | WatchFlags::MOVE
                | WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::ATTRIB
                | WatchFlags::MOVE_SELF
                | WatchFlags::DELETE_SELF,
        )
        .ok()?;
        for entry in fs::read_dir(pinned).ok()? {
            let name = entry.ok()?.file_name();
            if is_cache_name(&name) && name != published.file_name()? {
                return None;
            }
        }
        let mut burst = Self {
            dir: directory,
            queue,
            directory_watch,
            bytes: 0,
            files: 0,
        };
        burst.add(dir, published)?;
        let mut buf = [MaybeUninit::uninit(); 512];
        matches!(
            inotify::Reader::new(&burst.queue, &mut buf).next(),
            Err(rustix::io::Errno::AGAIN)
        )
        .then_some(burst)
    }

    fn add(&mut self, dir: &Path, published: &Path) -> Option<()> {
        if self.files >= MAX_FILES {
            return None;
        }
        let current = fs::metadata(dir).ok()?;
        let initial = self.dir.metadata().ok()?;
        if (current.dev(), current.ino()) != (initial.dev(), initial.ino()) {
            return None;
        }
        inotify::add_watch(
            &self.queue,
            published,
            WatchFlags::DONT_FOLLOW
                | WatchFlags::ATTRIB
                | WatchFlags::MODIFY
                | WatchFlags::CLOSE_WRITE
                | WatchFlags::MOVE_SELF
                | WatchFlags::DELETE_SELF,
        )
        .ok()?;
        let meta = fs::symlink_metadata(published).ok()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.dev() != initial.dev() {
            return None;
        }
        // Never subtract the previous size of a replacement. An overestimate
        // can only bring the next exact inventory forward.
        self.bytes = self.bytes.checked_add(meta.len())?;
        self.files += 1;
        (self.bytes <= CACHE_QUOTA_BYTES).then_some(())
    }

    fn saw_only_rename(&self, temp: &Path, published: &Path) -> bool {
        let mut buf = [MaybeUninit::uninit(); 1024];
        let mut events = inotify::Reader::new(&self.queue, &mut buf);
        let mut next = |flag, path: &Path| {
            let event = events.next().ok()?;
            (event.wd() == self.directory_watch
                && event.events() == flag
                && event.file_name()?.to_bytes() == path.file_name()?.as_bytes())
            .then_some(event.cookie())
        };
        next(ReadFlags::CREATE, temp) == Some(0)
            && next(ReadFlags::MOVED_FROM, temp).is_some_and(|cookie| {
                cookie != 0 && next(ReadFlags::MOVED_TO, published) == Some(cookie)
            })
            && matches!(events.next(), Err(rustix::io::Errno::AGAIN))
    }
}
