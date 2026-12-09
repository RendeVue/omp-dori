//! When Cataly may phone the owner, in three tiers the owner chooses at setup:
//!
//! - **call**: Cataly may call when an answer blocks work;
//! - **avoid**: only when it is truly urgent, with the reason recorded;
//! - **never**: no call at all; it waits for the next call time.
//!
//! A window is `<days> HH:MM-HH:MM` in the owner's zone (`mon-fri 09:00-21:00`, `sat,sun
//! 10:00-20:00`, `daily 00:00-07:00`). A window whose end is earlier runs past midnight and
//! belongs to the day it starts. Never beats avoid, avoid beats call, and a time outside every
//! call window counts as avoid.

use jiff::Zoned;
use jiff::civil::Weekday;

/// Day names, Monday first.
const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
/// How far ahead the next call time is looked for.
const LOOKAHEAD_MINUTES: i64 = 8 * 24 * 60;

/// One window: the days it starts on (bit 0 Monday) and its minutes after midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    days: u8,
    start: u16,
    end: u16,
}

/// The tier of one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tier {
    Call,
    Avoid,
    Never,
}

/// The owner's three lists. `call: None` means he has not been asked yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Hours {
    pub(crate) call: Option<Vec<Window>>,
    pub(crate) avoid: Vec<Window>,
    pub(crate) never: Vec<Window>,
}

fn day_index(name: &str) -> Option<u8> {
    DAYS.iter()
        .position(|d| *d == name)
        .and_then(|i| u8::try_from(i).ok())
}

/// `mon-fri`, `sat,sun`, `daily`, `*`, `weekdays`, `weekends` or one day, as a mask.
fn days_mask(text: &str) -> Option<u8> {
    match text {
        "daily" | "*" => return Some(0x7f),
        "weekdays" => return Some(0x1f),
        "weekends" => return Some(0x60),
        _ => {}
    }
    let mut mask = 0u8;
    for part in text.split(',') {
        let part = part.trim();
        if let Some((a, b)) = part.split_once('-') {
            let (mut i, end) = (day_index(a.trim())?, day_index(b.trim())?);
            loop {
                mask |= 1 << i;
                if i == end {
                    break;
                }
                i = (i + 1) % 7;
            }
        } else {
            mask |= 1 << day_index(part)?;
        }
    }
    (mask != 0).then_some(mask)
}

fn minutes(text: &str) -> Option<u16> {
    let (h, m) = text.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let (h, m) = (h.parse::<u16>().ok()?, m.parse::<u16>().ok()?);
    // 24:00 ends a window at midnight.
    (h < 24 && m < 60 || h == 24 && m == 0).then_some(h * 60 + m)
}

impl Window {
    /// Parses `[<days>] HH:MM-HH:MM`; days default to every day.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        const USAGE: &str = "expected \"<days> HH:MM-HH:MM\" such as \"mon-fri 09:00-21:00\", \
                             \"sat,sun 10:00-20:00\" or \"daily 00:00-07:00\"";
        let text = text.trim().to_ascii_lowercase();
        let (days, span) = match text.rsplit_once(' ') {
            Some((days, span)) => (days_mask(days.trim()).ok_or(USAGE)?, span),
            None => (0x7f, text.as_str()),
        };
        let (a, b) = span.split_once('-').ok_or(USAGE)?;
        let (start, end) = (minutes(a).ok_or(USAGE)?, minutes(b).ok_or(USAGE)?);
        if start == end || start >= 24 * 60 {
            return Err(USAGE.into());
        }
        Ok(Self { days, start, end })
    }

    /// Whether the window covers `minute` of weekday `day` (0 Monday).
    fn covers(self, day: u8, minute: u16) -> bool {
        let on = |d: u8| self.days & (1 << d) != 0;
        if self.start < self.end {
            on(day) && (self.start..self.end).contains(&minute)
        } else {
            (on(day) && minute >= self.start) || (on((day + 6) % 7) && minute < self.end)
        }
    }

    /// The canonical text, as `phone.status` shows it.
    pub(crate) fn text(self) -> String {
        let days = match self.days {
            0x7f => "daily".to_string(),
            mask => DAYS
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, d)| *d)
                .collect::<Vec<_>>()
                .join(","),
        };
        format!(
            "{days} {:02}:{:02}-{:02}:{:02}",
            self.start / 60,
            self.start % 60,
            self.end / 60,
            self.end % 60
        )
    }
}

fn weekday(z: &Zoned) -> u8 {
    match z.weekday() {
        Weekday::Monday => 0,
        Weekday::Tuesday => 1,
        Weekday::Wednesday => 2,
        Weekday::Thursday => 3,
        Weekday::Friday => 4,
        Weekday::Saturday => 5,
        Weekday::Sunday => 6,
    }
}

impl Hours {
    /// The tier at `day` (0 Monday) and `minute` after midnight.
    pub(crate) fn tier(&self, day: u8, minute: u16) -> Tier {
        if self.never.iter().any(|w| w.covers(day, minute)) {
            return Tier::Never;
        }
        if self.avoid.iter().any(|w| w.covers(day, minute)) {
            return Tier::Avoid;
        }
        match &self.call {
            Some(call) if call.iter().any(|w| w.covers(day, minute)) => Tier::Call,
            _ => Tier::Avoid,
        }
    }

    /// The tier at a moment in the owner's zone.
    pub(crate) fn tier_at(&self, at: &Zoned) -> Tier {
        let minute = u16::try_from(i32::from(at.hour()) * 60 + i32::from(at.minute())).unwrap_or(0);
        self.tier(weekday(at), minute)
    }

    /// The first minute from `from` on in the call tier, within eight days.
    pub(crate) fn next_call(&self, from: &Zoned) -> Option<Zoned> {
        let start = from
            .round(
                jiff::ZonedRound::new()
                    .smallest(jiff::Unit::Minute)
                    .mode(jiff::RoundMode::Ceil),
            )
            .ok()?;
        (0..LOOKAHEAD_MINUTES).find_map(|m| {
            let at = start.checked_add(jiff::Span::new().minutes(m)).ok()?;
            (self.tier_at(&at) == Tier::Call).then_some(at)
        })
    }

    /// The three lists as `phone.status` shows them.
    pub(crate) fn describe(&self) -> String {
        let list = |w: &[Window]| {
            if w.is_empty() {
                "none".to_string()
            } else {
                w.iter().map(|w| w.text()).collect::<Vec<_>>().join("; ")
            }
        };
        match &self.call {
            None => "not asked yet (call_hours unset)".into(),
            Some(call) => format!(
                "call: {}; avoid (urgent only): {}; never: {}; any other time counts as avoid",
                list(call),
                list(&self.avoid),
                list(&self.never)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hours(call: &[&str], avoid: &[&str], never: &[&str]) -> Hours {
        let all = |l: &[&str]| l.iter().map(|w| Window::parse(w).unwrap()).collect();
        Hours {
            call: Some(all(call)),
            avoid: all(avoid),
            never: all(never),
        }
    }

    #[test]
    fn windows_parse_days_and_refuse_nonsense() {
        assert_eq!(
            Window::parse("mon-fri 09:00-21:00").unwrap().text(),
            "mon,tue,wed,thu,fri 09:00-21:00"
        );
        assert_eq!(
            Window::parse("Sat,Sun 10:00-20:00").unwrap().text(),
            "sat,sun 10:00-20:00"
        );
        assert_eq!(
            Window::parse("23:00-07:00").unwrap().text(),
            "daily 23:00-07:00"
        );
        assert_eq!(
            Window::parse("fri-mon 22:00-24:00").unwrap().text(),
            "mon,fri,sat,sun 22:00-24:00"
        );
        for bad in [
            "someday 09:00-10:00",
            "mon 9-10",
            "mon 25:00-26:00",
            "mon 10:00-10:00",
            "",
        ] {
            assert!(Window::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn never_beats_avoid_beats_call_and_gaps_count_as_avoid() {
        let h = hours(
            &["mon-fri 09:00-22:00", "sat,sun 11:00-20:00"],
            &["daily 12:00-13:00", "daily 22:00-24:00"],
            &["daily 00:00-08:00", "sun 18:00-20:00"],
        );
        assert_eq!(h.tier(0, 10 * 60), Tier::Call, "monday morning");
        assert_eq!(h.tier(0, 12 * 60 + 30), Tier::Avoid, "lunch");
        assert_eq!(h.tier(0, 23 * 60), Tier::Avoid, "late evening");
        assert_eq!(h.tier(1, 3 * 60), Tier::Never, "night");
        assert_eq!(
            h.tier(5, 9 * 60),
            Tier::Avoid,
            "saturday before 11 is outside every call window"
        );
        assert_eq!(
            h.tier(6, 19 * 60),
            Tier::Never,
            "sunday dinner beats the call window"
        );
    }

    #[test]
    fn a_window_past_midnight_belongs_to_its_start_day() {
        let h = hours(&["daily 08:00-23:00"], &[], &["fri 23:00-02:00"]);
        assert_eq!(h.tier(4, 23 * 60 + 30), Tier::Never, "friday night");
        assert_eq!(
            h.tier(5, 60),
            Tier::Never,
            "early saturday, from friday's window"
        );
        assert_eq!(
            h.tier(6, 60),
            Tier::Avoid,
            "early monday is not covered: sunday has no window"
        );
    }

    #[test]
    fn the_next_call_time_skips_never_and_avoid() {
        let h = hours(&["mon-fri 09:00-18:00"], &[], &["daily 00:00-07:00"]);
        // Saturday 2026-12-12 03:10 in Seoul: the next call time is Monday 09:00.
        let at: Zoned = "2026-12-12T03:10:00+09:00[Asia/Seoul]".parse().unwrap();
        assert_eq!(h.tier_at(&at), Tier::Never);
        let next = h.next_call(&at).unwrap();
        assert_eq!(next.to_string(), "2026-12-14T09:00:00+09:00[Asia/Seoul]");
        let none = Hours {
            call: Some(Vec::new()),
            ..Hours::default()
        };
        assert!(none.next_call(&at).is_none());
    }
}
