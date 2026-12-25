//! How much shows of the text that streams in. Uneven delivery is evened out into a steady pace.

use std::collections::HashMap;
use std::time::Duration;

use stead_protocol::thread_log::ItemId;

/// In how many seconds most of what hasn't shown yet does. So the more there is, the faster it
/// goes, and it never falls far behind.
const CATCH_UP: f64 = 0.5;

/// The same for text that is complete.
const CATCH_UP_AT_END: f64 = 0.12;

/// The slowest that text shows, in bytes per second.
const SLOWEST: f64 = 40.0;

/// How long it takes without more of a text for its last word to show, though it may not be whole.
const QUIET: Duration = Duration::from_millis(400);

/// The most bytes that are held back until the rest of the word is there. Most links are shorter,
/// and text in a script that has no spaces between words is longer.
const LONGEST_WORD: usize = 200;

/// The texts that are streaming in, or that haven't shown in full yet. Any other shows in full.
#[derive(Debug, Default)]
pub(crate) struct Pace {
    texts: HashMap<ItemId, Text>,
}

#[derive(Debug)]
struct Text {
    /// How many bytes there are.
    arrived: usize,
    /// How many of them have had their time to show.
    shown: f64,
    /// How many showed when the text was last quiet. None of them goes away again.
    kept: usize,
    /// Whether there may be more.
    live: bool,
    /// How long ago the last of them had shown.
    quiet: Duration,
}

impl Text {
    fn is_behind(&self) -> bool {
        self.shown < self.arrived as f64
    }

    fn is_quiet(&self) -> bool {
        self.quiet >= QUIET
    }

    fn moves(&self) -> bool {
        self.is_behind() || !self.is_quiet()
    }
}

impl Pace {
    /// Takes a text that has just grown from `before` bytes to `now`. Unless it is `smooth`, all of
    /// it has its time to show at once.
    pub(super) fn arrive(&mut self, id: &ItemId, before: usize, now: usize, smooth: bool) {
        let text = self.texts.entry(id.clone()).or_insert(Text {
            arrived: before,
            shown: before as f64,
            kept: before,
            live: true,
            quiet: Duration::ZERO,
        });
        text.arrived = now;
        text.shown = if smooth {
            text.shown.min(now as f64)
        } else {
            now as f64
        };
        // A plan can get shorter.
        text.kept = text.kept.min(now);
        text.live = true;
        text.quiet = Duration::ZERO;
    }

    /// Takes note that there won't be more of the texts that `is_over` is true for.
    pub(super) fn finish(&mut self, is_over: impl Fn(&ItemId) -> bool) {
        for (id, text) in &mut self.texts {
            text.live &= !is_over(id);
        }
        self.drop_done();
    }

    /// Gives all that is there its time to show, for when text isn't to be smooth any more.
    pub(super) fn catch_up(&mut self) {
        for text in self.texts.values_mut() {
            text.shown = text.arrived as f64;
        }
        self.drop_done();
    }

    /// Shows every text in full.
    pub(super) fn clear(&mut self) {
        self.texts.clear();
    }

    /// Lets time pass.
    pub(super) fn pass(&mut self, time: Duration) {
        for text in self.texts.values_mut() {
            let left = text.arrived as f64 - text.shown;
            if left <= 0.0 {
                text.quiet = text.quiet.saturating_add(time);
                if text.is_quiet() {
                    text.kept = text.arrived;
                }
            } else {
                let within = if text.live { CATCH_UP } else { CATCH_UP_AT_END };
                let speed = (left / within).max(SLOWEST);
                text.shown += (speed * time.as_secs_f64()).min(left);
            }
        }
        self.drop_done();
    }

    fn drop_done(&mut self) {
        self.texts.retain(|_, text| text.live || text.is_behind());
    }

    /// Whether there is any text that hasn't had its time to show.
    pub(super) fn any_behind(&self) -> bool {
        self.texts.values().any(Text::is_behind)
    }

    /// Whether more of any text shows once time passes, without any more of it arriving.
    pub(super) fn any_moves(&self) -> bool {
        self.texts.values().any(Text::moves)
    }

    /// Whether some of this item's text hasn't had its time to show.
    pub(crate) fn is_behind(&self, id: &ItemId) -> bool {
        self.texts.get(id).is_some_and(Text::is_behind)
    }

    /// Whether more of this item's text shows once time passes, without any more of it arriving.
    pub(crate) fn moves(&self, id: &ItemId) -> bool {
        self.texts.get(id).is_some_and(Text::moves)
    }

    /// What shows of the text of an item, and whether more of it is still to come. Only whole
    /// words do, so that none jumps to the next line as it grows.
    pub(crate) fn so_far<'t>(&self, id: &ItemId, all: &'t str) -> (&'t str, bool) {
        let Some(text) = self.texts.get(id) else {
            return (all, false);
        };
        let shown = all.floor_char_boundary(text.shown as usize);
        let words = whole_words(&all[..shown]).max(all.floor_char_boundary(text.kept));
        (&all[..words.min(shown)], true)
    }
}

/// Where the last whole word of `text` ends, with what is around it.
fn whole_words(text: &str) -> usize {
    let mut chars = text.char_indices().rev();
    let end = chars.find(|(_, c)| c.is_whitespace() || is_word_by_itself(*c));
    let end = end.map_or(0, |(at, c)| at + c.len_utf8());
    if text.len() - end > LONGEST_WORD {
        text.len()
    } else {
        end
    }
}

/// Whether a line can break after `c` without a space, as in Chinese and Japanese.
fn is_word_by_itself(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}')
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(33);

    fn item() -> ItemId {
        ItemId::new("a1")
    }

    /// What shows of `all` after each of `frames` frames.
    fn frames<'t>(pace: &mut Pace, all: &'t str, frames: usize) -> Vec<&'t str> {
        let shown = (0..frames).map(|_| {
            pace.pass(FRAME);
            pace.so_far(&item(), all).0
        });
        shown.collect()
    }

    #[test]
    fn a_burst_shows_at_a_steady_pace() {
        let all = "word ".repeat(80);
        let mut pace = Pace::default();
        pace.arrive(&item(), 0, all.len(), true);
        let shown = frames(&mut pace, &all, 60);
        let steps = shown.windows(2).map(|it| it[1].len() - it[0].len());
        // At no time more than a line of it, of 400 characters in all.
        assert!(steps.max().unwrap() <= 40, "{shown:?}");
        assert!(shown[0].len() <= 40, "{shown:?}");
        assert_eq!(shown[59], all);
    }

    #[test]
    fn it_never_falls_far_behind() {
        // 100 characters every 100 ms are more than anyone reads.
        let all = "word ".repeat(2000);
        let mut pace = Pace::default();
        for arrived in (100..=all.len()).step_by(100) {
            pace.arrive(&item(), arrived - 100, arrived, true);
            let shown = frames(&mut pace, &all, 3);
            let behind = arrived - shown[2].len();
            // What arrives in about half a second.
            assert!(behind < 600, "{behind} at {arrived}");
        }
        pace.finish(|_| true);
        assert_eq!(*frames(&mut pace, &all, 20).last().unwrap(), all);
        assert!(!pace.any_moves());
    }

    #[test]
    fn only_whole_words_show_until_the_text_is_quiet() {
        let all = "one two three";
        let mut pace = Pace::default();
        pace.arrive(&item(), 0, 10, false);
        pace.pass(FRAME);
        assert_eq!(pace.so_far(&item(), &all[..10]), ("one two ", true));
        assert!(pace.any_moves());
        pace.pass(QUIET);
        assert_eq!(pace.so_far(&item(), &all[..10]), ("one two th", true));
        assert!(!pace.any_moves());
        // What has shown doesn't go away while the word is still growing.
        pace.arrive(&item(), 10, 11, false);
        assert_eq!(pace.so_far(&item(), &all[..11]), ("one two th", true));
        pace.arrive(&item(), 11, all.len(), false);
        pace.finish(|_| true);
        assert_eq!(pace.so_far(&item(), all), (all, false));
    }

    #[test]
    fn without_motion_nothing_is_behind() {
        let all = "one two three";
        let mut pace = Pace::default();
        pace.arrive(&item(), 0, all.len(), false);
        assert!(!pace.any_behind());
        // Its last word waits from the start on.
        pace.pass(QUIET);
        assert_eq!(pace.so_far(&item(), all), (all, true));
        // What was behind when motion was turned off isn't any more.
        pace.arrive(&item(), all.len(), 2 * all.len(), true);
        pace.finish(|_| true);
        assert!(pace.any_behind());
        pace.catch_up();
        assert!(!pace.any_moves());
    }

    #[test]
    fn a_text_that_gets_shorter_keeps_to_whole_words() {
        let mut pace = Pace::default();
        pace.arrive(&item(), 0, 30, false);
        pace.pass(QUIET);
        pace.arrive(&item(), 30, 5, false);
        pace.arrive(&item(), 5, 11, false);
        assert_eq!(pace.so_far(&item(), "a new plan."), ("a new ", true));
    }

    #[test]
    fn text_that_was_there_before_shows_at_once() {
        let all = "one two three four ";
        let mut pace = Pace::default();
        assert_eq!(pace.so_far(&item(), all), (all, false));
        pace.arrive(&item(), 8, all.len(), true);
        assert_eq!(pace.so_far(&item(), all), ("one two ", true));
    }

    #[test]
    fn a_character_shows_whole() {
        let all = "日本語のテキスト";
        let mut pace = Pace::default();
        pace.arrive(&item(), 0, all.len(), true);
        let shown = frames(&mut pace, all, 60);
        assert!(shown.iter().any(|it| !it.is_empty() && *it != all));
        assert_eq!(shown[59], all);
    }
}
