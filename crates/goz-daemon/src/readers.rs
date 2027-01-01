//! Threads that list several folders of a volume at once, for a read of all.
//!
//! An SSD answers many requests in the time of one, and reading one folder
//! after another leaves it waiting. These threads only list: the tail thread
//! alone follows the changes, chooses the folders and applies what they hold.
//!
//! A rename waits for every open folder below it, and FAT refuses it unless
//! there are fewer of them each time it looks. So once one of these threads is
//! told that somebody waits, all drop what they read and open nothing more
//! until the tail has let the rename through ([`Readers::go_on`]).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use goz_core::dir_list;
use goz_core::index::ListedEntry;
use goz_core::treesync::Job;
use goz_winfs::{DirList, ListRead, ThreadIoHandle};
use parking_lot::Mutex;

/// How long the disk may take for the next names of a folder. A disk that
/// spins up needs some of it.
const READ_LIMIT: Duration = Duration::from_secs(30);

/// The same for a read at low priority, which others can keep from the disk.
const LOW_READ_LIMIT: Duration = Duration::from_secs(2);

/// How long a listing waits for the disk before it looks whether to go on.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// How reading a folder ended.
pub(crate) enum FolderRead {
    All(Vec<ListedEntry>),
    Failed(io::Error),
    /// Dropped before the end, which says nothing about the folder.
    GivenUp,
    /// Dropped for somebody who waits for it to be closed.
    Wanted,
}

/// Reads what an open folder holds for as long as `go_on` says, which it asks
/// between reads and every [`LOOK_EVERY`]. `None` when it cannot be listed
/// this way.
pub(crate) fn read_guarded(
    folder: &mut DirList,
    low: bool,
    mut go_on: impl FnMut() -> Result<bool>,
) -> Result<Option<FolderRead>> {
    let mut entries = Vec::new();
    let mut got = Instant::now();
    loop {
        match folder.next(LOOK_EVERY) {
            Ok(ListRead::Entries(buf)) => {
                if let Err(e) = dir_list::parse(buf, &mut entries) {
                    tracing::debug!(error = %e, "a folder's names could not be parsed");
                    return Ok(None);
                }
                got = Instant::now();
            }
            Ok(ListRead::End) => return Ok(Some(FolderRead::All(entries))),
            Ok(ListRead::Wanted) => return Ok(Some(FolderRead::Wanted)),
            // Kept from the disk, it is read again at normal priority.
            Ok(ListRead::Idle) if low && got.elapsed() >= LOW_READ_LIMIT => {
                return Ok(Some(FolderRead::GivenUp));
            }
            Ok(ListRead::Idle) if got.elapsed() < READ_LIMIT => {}
            Ok(ListRead::Idle) => {
                return Ok(Some(FolderRead::Failed(io::ErrorKind::TimedOut.into())));
            }
            Err(_) => return Ok(None),
        }
        if !go_on()? {
            return Ok(Some(FolderRead::GivenUp));
        }
    }
}

struct Order {
    job: Job,
    path: Vec<u16>,
    low: bool,
    losses: u64,
}

/// A folder that was read, or not.
pub(crate) struct Done {
    pub(crate) job: Job,
    /// How often changes had been lost when it was ordered.
    pub(crate) losses: u64,
    /// `None` when it can only be listed plainly, which is the tail's to do.
    pub(crate) read: Option<FolderRead>,
}

struct Shared {
    orders: Mutex<Receiver<Order>>,
    stop: AtomicBool,
    /// Somebody waits for the folders to be closed.
    wanted: AtomicBool,
}

impl Shared {
    fn drop_all(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.wanted.load(Ordering::Acquire)
    }

    fn list(&self, path: &[u16], low: bool) -> Option<FolderRead> {
        if self.drop_all() {
            return Some(FolderRead::GivenUp);
        }
        let mut folder = DirList::open(path).ok()?;
        if low {
            folder.low_priority();
        }
        let read = read_guarded(&mut folder, low, || Ok(!self.drop_all()));
        // Said before this folder is closed: another opened in its place would
        // have the rename refused.
        if matches!(read, Ok(Some(FolderRead::Wanted))) {
            self.wanted.store(true, Ordering::Release);
        }
        if folder.close() {
            self.wanted.store(true, Ordering::Release);
        }
        read.unwrap_or(None)
    }
}

/// See the [module documentation](self). Dropping it ends the threads.
pub(crate) struct Readers {
    orders: Option<Sender<Order>>,
    done: Receiver<Done>,
    shared: Arc<Shared>,
    threads: Vec<(JoinHandle<()>, ThreadIoHandle)>,
    ordered: usize,
    /// When a folder was last ordered or done.
    moved: Instant,
}

impl Readers {
    pub(crate) fn start(threads: usize) -> io::Result<Self> {
        let (orders, rx) = mpsc::channel();
        let (tx, done) = mpsc::channel();
        let mut readers = Self {
            orders: Some(orders),
            done,
            shared: Arc::new(Shared {
                orders: Mutex::new(rx),
                stop: AtomicBool::new(false),
                wanted: AtomicBool::new(false),
            }),
            threads: Vec::with_capacity(threads),
            ordered: 0,
            moved: Instant::now(),
        };
        for _ in 0..threads {
            let (shared, tx) = (Arc::clone(&readers.shared), tx.clone());
            let (io_tx, io_rx) = mpsc::sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("goz-reader".into())
                .spawn(move || {
                    let io = goz_winfs::current_thread_io_handle();
                    let usable = io.is_ok();
                    let _ = io_tx.send(io);
                    if !usable {
                        return; // and `start` fails
                    }
                    loop {
                        let order = shared.orders.lock().recv();
                        let Ok(Order {
                            job,
                            path,
                            low,
                            losses,
                        }) = order
                        else {
                            break;
                        };
                        let read = shared.list(&path, low);
                        if tx.send(Done { job, losses, read }).is_err() {
                            break;
                        }
                    }
                })?;
            let io = io_rx.recv().map_err(io::Error::other)?;
            readers
                .threads
                .push((thread, io.map_err(io::Error::other)?));
        }
        Ok(readers)
    }

    /// Folders ordered and not done.
    pub(crate) fn ordered(&self) -> usize {
        self.ordered
    }

    /// Whether to order more: each thread has its next folder waiting, and
    /// few are chosen long before they are read.
    pub(crate) fn has_room(&self) -> bool {
        self.ordered < 2 * self.threads.len()
    }

    /// Has the folder at `path` read, at `low` priority if it can.
    pub(crate) fn order(&mut self, job: Job, path: Vec<u16>, low: bool, losses: u64) {
        if let Some(orders) = &self.orders
            && orders
                .send(Order {
                    job,
                    path,
                    low,
                    losses,
                })
                .is_ok()
        {
            self.ordered += 1;
            self.moved = Instant::now();
        }
    }

    /// Every folder done, waiting a moment for the first when any is ordered.
    pub(crate) fn take(&mut self) -> Result<Vec<Done>> {
        if self.ordered == 0 {
            return Ok(Vec::new());
        }
        let mut all: Vec<Done> = self.done.recv_timeout(LOOK_EVERY).into_iter().collect();
        all.extend(self.done.try_iter());
        self.ordered -= all.len();
        if !all.is_empty() {
            self.moved = Instant::now();
        } else if self.threads.iter().any(|(t, _)| t.is_finished()) {
            bail!("a thread that reads folders has ended");
        } else if self.moved.elapsed() >= READ_LIMIT {
            // A folder that takes longer to open than that is stuck there, and
            // no one else looks after these threads.
            self.cancel();
            self.moved = Instant::now();
        }
        Ok(all)
    }

    /// Whether somebody waits for the folders to be closed. They are, once
    /// none is ordered any more.
    pub(crate) fn wanted(&self) -> bool {
        self.shared.wanted.load(Ordering::Acquire)
    }

    /// Lets folders be opened again.
    pub(crate) fn go_on(&self) {
        self.shared.wanted.store(false, Ordering::Release);
    }

    fn cancel(&self) {
        for (_, io) in &self.threads {
            let _ = goz_winfs::cancel_synchronous_io(io);
        }
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.orders = None;
        while self.threads.iter().any(|(t, _)| !t.is_finished()) {
            self.cancel();
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
