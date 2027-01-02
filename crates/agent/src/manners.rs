//! Lets other programs go before the video if several people are connected, so that the computer does not get slow for
//! whoever sits there when all of them watch one.
//!
//! Only on Windows. Linux and macOS give every program its share anyway, so there it made hardly any difference.

use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
};

/// How many people get pictures.
static PEOPLE: AtomicUsize = AtomicUsize::new(0);

/// For the thread that makes the pictures for one of them.
pub(crate) struct Manners {
    /// Since the last look.
    made_one: AtomicBool,
}

impl Manners {
    const LOOK: Duration = Duration::from_millis(100);

    pub fn new() -> Self {
        PEOPLE.fetch_add(1, Ordering::Relaxed);
        Self { made_one: AtomicBool::new(false) }
    }

    /// To be called by the thread that encodes, after each picture.
    pub fn made_one(&self) {
        self.made_one.store(true, Ordering::Relaxed);
        let is_alone = PEOPLE.load(Ordering::Relaxed) == 1;
        let priority = if is_alone { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_BELOW_NORMAL };
        // SAFETY: the handle always stands for this thread.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
    }

    /// A thread that lets others go first gets nothing at all while they use all processors. The picture would stand still,
    /// just when somebody wants to find out what makes the computer so busy. So if there was none for a while, the next one
    /// does not have to wait. If there was nothing to do, this makes no difference.
    pub async fn keep_going(&self, thread: &JoinHandle<()>) {
        while !thread.is_finished() {
            tokio::time::sleep(Self::LOOK).await;
            if !self.made_one.swap(false, Ordering::Relaxed) {
                // SAFETY: the handle is there for as long as we borrow it, also if the thread has ended.
                unsafe { SetThreadPriority(thread.as_raw_handle(), THREAD_PRIORITY_NORMAL) };
            }
        }
    }
}

impl Drop for Manners {
    fn drop(&mut self) {
        PEOPLE.fetch_sub(1, Ordering::Relaxed);
    }
}
