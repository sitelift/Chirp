//! Which words of a live transcript are settled.
//!
//! Each decode of the audio so far gives a list of words. `stable` grows by
//! the words that the last two decodes agree on, word for word, after the
//! words already stable; it never shrinks or changes. `tentative` is the
//! rest of the newest decode.
//!
//! Words already stable are not compared again. Comparing whole decodes from
//! the start (a plain common prefix) stalls: when one early word flips
//! between decodes ("They" / "The", "said." / "said,"), nothing after it can
//! ever become stable. On 47 LibriSpeech clips decoded every 300 ms, the
//! plain prefix left 31% of the words stable before the end; this rule
//! leaves all but the last few. See docs/v2/SERVER.md.

/// How many consecutive decodes must agree on a word. Three decodes changed
/// a third fewer stable words afterwards, for 0.3 s more delay.
const AGREEING_DECODES: usize = 2;

#[derive(Default)]
pub struct Partials {
    stable: Vec<String>,
    recent: Vec<Vec<String>>,
    sent: Option<(String, String)>,
}

impl Partials {
    /// Take a new decode. Returns `(stable, tentative)` when either changed
    /// since the last call that returned something.
    pub fn update(&mut self, newest: Vec<String>) -> Option<(String, String)> {
        self.recent.push(newest);
        if self.recent.len() > AGREEING_DECODES {
            self.recent.remove(0);
        }
        let n = self.stable.len();
        // The decodes must still line up with the stable words: at least as
        // long, with the last stable word in the same place (case and
        // punctuation aside). A decode that merged or split words before
        // that point is not used to extend.
        let lines_up = |words: &Vec<String>| {
            words.len() >= n && (n == 0 || same_word(&words[n - 1], &self.stable[n - 1]))
        };
        if self.recent.len() == AGREEING_DECODES && self.recent.iter().all(lines_up) {
            let newest = self.recent.last().unwrap();
            let agreed = (n..newest.len())
                .take_while(|&i| self.recent.iter().all(|d| d.get(i) == Some(&newest[i])))
                .count();
            self.stable.extend_from_slice(&newest[n..n + agreed]);
        }
        let newest = self.recent.last().unwrap();
        let tentative = newest.get(self.stable.len()..).unwrap_or_default().join(" ");
        let now = (self.stable.join(" "), tentative);
        if self.sent.as_ref() == Some(&now) {
            return None;
        }
        self.sent = Some(now.clone());
        Some(now)
    }
}

fn same_word(a: &str, b: &str) -> bool {
    let key = |w: &str| w.chars().filter(|c| c.is_alphanumeric() || *c == '\'').flat_map(char::to_lowercase).collect::<String>();
    key(a) == key(b)
}

pub fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(p: &mut Partials, text: &str) -> Option<(String, String)> {
        p.update(words(text))
    }

    #[test]
    fn first_decode_is_all_tentative() {
        let mut p = Partials::default();
        assert_eq!(step(&mut p, "Hello there"), Some(("".into(), "Hello there".into())));
    }

    #[test]
    fn words_two_decodes_agree_on_become_stable() {
        let mut p = Partials::default();
        step(&mut p, "Hello there.");
        assert_eq!(step(&mut p, "Hello there, how"), Some(("Hello".into(), "there, how".into())));
        assert_eq!(step(&mut p, "Hello there, how are"), Some(("Hello there, how".into(), "are".into())));
    }

    #[test]
    fn unchanged_partials_are_not_repeated() {
        let mut p = Partials::default();
        step(&mut p, "a b");
        assert_eq!(step(&mut p, "a b"), Some(("a b".into(), "".into())));
        assert_eq!(step(&mut p, "a b"), None);
    }

    #[test]
    fn stable_never_shrinks_or_changes() {
        let decodes = [
            "the cat", "the cat sat", "the cat sat on", "a cat sat on the", "the cat sat on the mat",
            "the", "", "the cat sat on the mat today", "the cat sat on the mat today", "x y z",
        ];
        let mut p = Partials::default();
        let mut last_stable: Vec<String> = Vec::new();
        for d in decodes {
            if let Some((stable, _)) = step(&mut p, d) {
                let stable = words(&stable);
                assert!(stable.len() >= last_stable.len(), "{d}: {stable:?} shrank from {last_stable:?}");
                assert_eq!(stable[..last_stable.len()], last_stable[..], "{d}: stable words changed");
                last_stable = stable;
            }
        }
        assert_eq!(last_stable.join(" "), "the cat sat on the mat today");
    }

    #[test]
    fn a_word_that_flips_after_becoming_stable_does_not_block_the_rest() {
        // Seen on a real clip: two early decodes agreed on "They", later
        // ones said "the". The stable words stay, and later words settle.
        let mut p = Partials::default();
        step(&mut p, "They count had three.");
        step(&mut p, "They count had thrown in the");
        assert_eq!(step(&mut p, "the Count had thrown himself"), Some(("They count had thrown".into(), "himself".into())));
        assert_eq!(
            step(&mut p, "the Count had thrown himself back"),
            Some(("They count had thrown himself".into(), "back".into()))
        );
    }

    #[test]
    fn decodes_that_no_longer_line_up_settle_nothing() {
        let mut p = Partials::default();
        step(&mut p, "every one came");
        step(&mut p, "every one came");
        // Merged words shift the positions after them: nothing is settled
        // until two decodes line up with the stable words again.
        assert_eq!(step(&mut p, "everyone came here now"), Some(("every one came".into(), "now".into())));
        assert_eq!(step(&mut p, "everyone came here now"), None);
        step(&mut p, "every one came here now");
        assert_eq!(step(&mut p, "every one came here now too"), Some(("every one came here now".into(), "too".into())));
    }
}
