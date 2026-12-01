//! Сроки scheduler и те же сроки для отображения в админке.

use briefly_searcher_storage::FeedScheduleState;
use chrono::{DateTime, TimeDelta, Utc};
use laravel::config::Section;

#[derive(Section)]
pub struct FeedTiming {
    #[env("POLL_INTERVAL_SECS", default = 600)]
    poll_interval_secs: u32,
    #[env("REQUEST_DELAY_SECS", default = 2)]
    pub request_delay_secs: u32,
}

pub struct FeedDeadlines {
    pub telegram: Option<DateTime<Utc>>,
    pub request: Option<DateTime<Utc>>,
    pub poll: Option<DateTime<Utc>>,
}

impl FeedTiming {
    pub fn deadlines(&self, state: FeedScheduleState) -> FeedDeadlines {
        FeedDeadlines {
            telegram: state.flood_wait_until,
            request: state
                .last_request_at
                .map(|last| last + TimeDelta::seconds(self.request_delay_secs.into())),
            // Без незавершённого прохода последний успешный запрос завершил проход.
            poll: state
                .last_successful_request_at
                .filter(|_| state.resume_before.is_none())
                .map(|last| last + TimeDelta::seconds(self.poll_interval_secs.into())),
        }
    }
}

impl FeedDeadlines {
    pub fn due_at(&self) -> Option<DateTime<Utc>> {
        self.telegram.max(self.request).max(self.poll)
    }
}
