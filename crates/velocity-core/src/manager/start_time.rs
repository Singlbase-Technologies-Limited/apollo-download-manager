//! A download's own start time (#350; PO decisions, 2026-11-05). It is set in the Add dialog or
//! later from a waiting download's menu, and beats the schedule's daily window: the download
//! waits until then, and starts at once if the time passed while the app was closed. Once it
//! starts, the time is cleared, so it never starts twice.

use jiff::civil::DateTime;

use super::{Download, Manager};
use crate::domain::{ClockMove, DownloadStatus, ErrorCode, ScheduleWindow, WaitReason, WaitsUntil};
use crate::local_clock::utc_offset_text;
use crate::queue::LocalTime;

impl Manager {
    /// Gives an unfinished download that isn't running its own start time, or takes it away
    /// with `None`. A time un-pauses a paused download, and the window no longer holds it back.
    /// `InvalidState` for one running, finished or waiting for the network;
    /// `ConfirmationRequired` for a paused one that came back without its login.
    pub fn set_start_at(&mut self, id: &str, at: Option<DateTime>) -> Result<(), ErrorCode> {
        let d = self.downloads.get_mut(id).ok_or(ErrorCode::NotFound)?;
        if d.running
            || d.record.status.is_terminal()
            || d.record.status == DownloadStatus::WaitingForNetwork
        {
            return Err(ErrorCode::InvalidState);
        }
        if at.is_some() && d.paused && d.needs_login {
            return Err(ErrorCode::ConfirmationRequired);
        }
        d.start_at = at;
        // The clock it is set by (#606).
        d.start_at_utc_offset = at.and(self.utc_offset);
        if at.is_some() {
            d.scheduled = false;
            d.paused = false;
            d.record.status = d.waiting_status();
        }
        self.mark(id);
        self.fill();
        Ok(())
    }

    /// The computer's clock is `secs` east of UTC now (#606). The app says so before each tick, so
    /// a start time set later keeps the clock it was set by.
    pub fn set_utc_offset(&mut self, secs: i32) {
        self.utc_offset = Some(secs);
    }

    /// The schedule's window open now, or the next one, at the last tick's local time.
    pub(super) fn schedule_window(&self) -> Option<ScheduleWindow> {
        let now = self.local?;
        let window = self.settings.schedule.window_from(now)?;
        Some(ScheduleWindow {
            opens: LocalTime(window.opens).to_string(),
            closes: LocalTime(window.closes).to_string(),
            open: window.opens <= now,
        })
    }

    /// Why `d` waits, and until when: its own start time, or the schedule's next window while
    /// it waits for one, or that the schedule never opens (#593). `None` unless it is queued.
    pub(super) fn waits_until(&self, d: &Download) -> Option<WaitsUntil> {
        if d.running || d.paused || d.record.status != DownloadStatus::Queued {
            return None;
        }
        if let Some(at) = d.start_at {
            let clock_moved = match (d.start_at_utc_offset, self.utc_offset) {
                (Some(then), Some(now)) if then != now => Some(ClockMove {
                    from: utc_offset_text(then),
                    to: utc_offset_text(now),
                }),
                _ => None,
            };
            return Some(WaitsUntil {
                reason: WaitReason::ChosenTime,
                at: Some(LocalTime(at).to_string()),
                clock_moved,
            });
        }
        if !d.scheduled || self.window_open {
            return None;
        }
        let Some(window) = self.settings.schedule.window_from(self.local?) else {
            // On, yet with no window: Settings says it never opens, and so does the download.
            return self.settings.schedule.enabled.then_some(WaitsUntil {
                reason: WaitReason::ScheduleNeverOpens,
                at: None,
                clock_moved: None,
            });
        };
        Some(WaitsUntil {
            reason: WaitReason::Schedule,
            at: Some(LocalTime(window.opens).to_string()),
            clock_moved: None,
        })
    }
}
