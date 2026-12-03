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
//! plain prefix left 31% of the words stable before the end. So each decode
//! is first aligned with the stable words (by their last few words, allowing
//! changed, merged or split words), and only what follows them is compared.
//! See docs/v2/SERVER.md.

/// How many consecutive decodes must agree on a word. On the same clips,
/// three changed half as many stable words afterwards, for 0.3 s more delay.
const AGREEING_DECODES: usize = 2;
/// How many of the last stable words are used to find where they end in a decode.
const ALIGN_WORDS: usize = 6;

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
        if self.recent.len() == AGREEING_DECODES {
            let starts: Option<Vec<usize>> = self.recent.iter().map(|d| continuation(&self.stable, d)).collect();
            if let Some(starts) = starts {
                let (newest, from) = (self.recent.last().unwrap(), *starts.last().unwrap());
                let agreed = (0..)
                    .take_while(|&i| {
                        newest.get(from + i).is_some()
                            && self.recent.iter().zip(&starts).all(|(d, &s)| d.get(s + i) == newest.get(from + i))
                    })
                    .count();
                self.stable.extend_from_slice(&newest[from..from + agreed]);
            }
        }
        let newest = self.recent.last().unwrap();
        let from = continuation(&self.stable, newest).unwrap_or(self.stable.len().min(newest.len()));
        let now = (self.stable.join(" "), newest[from..].join(" "));
        if self.sent.as_ref() == Some(&now) {
            return None;
        }
        self.sent = Some(now.clone());
        Some(now)
    }
}

/// Where the stable words end in `decode`: the prefix length, within three
/// words of the stable length, whose last words best match the last stable
/// words (case and punctuation aside; ties go to the same length). Always
/// the best match, however poor: a stable word the recognizer later
/// changed must not stop the words after it from settling. None only when
/// the decode is too short to reach the stable words.
fn continuation(stable: &[String], decode: &[String]) -> Option<usize> {
    let n = stable.len();
    if n == 0 {
        return Some(0);
    }
    let k = n.min(ALIGN_WORDS);
    let tail: Vec<String> = stable[n - k..].iter().map(|w| key(w)).collect();
    (n.saturating_sub(3)..=(n + 3).min(decode.len()))
        .map(|p| {
            let window: Vec<String> = decode[p.saturating_sub(k)..p].iter().map(|w| key(w)).collect();
            ((edit_distance(&tail, &window), p.abs_diff(n)), p)
        })
        .min()
        .map(|(_, p)| p)
}

fn key(word: &str) -> String {
    word.chars().filter(|c| c.is_alphanumeric() || *c == '\'').flat_map(char::to_lowercase).collect()
}

fn edit_distance(a: &[String], b: &[String]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut diagonal = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let above = row[j];
            row[j] = (diagonal + usize::from(a[i - 1] != b[j - 1])).min(above + 1).min(row[j - 1] + 1);
            diagonal = above;
        }
    }
    row[b.len()]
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
    fn merged_words_before_the_new_ones_still_line_up() {
        let mut p = Partials::default();
        step(&mut p, "I think every one came");
        step(&mut p, "I think every one came");
        // "every one" became "everyone": the stable words keep their spelling,
        // and the words after them still settle.
        assert_eq!(step(&mut p, "I think everyone came here now"), Some(("I think every one came".into(), "here now".into())));
        assert_eq!(step(&mut p, "I think everyone came here now"), Some(("I think every one came here now".into(), "".into())));
    }

    #[test]
    fn wrong_stable_words_do_not_stall_the_rest() {
        // Seen at a 150 ms interval: near-identical early decodes agreed on
        // wrong words. Later decodes no longer resemble them, but the words
        // after them still settle.
        let mut p = Partials::default();
        step(&mut p, "From the respect of her on her sides to the to");
        step(&mut p, "From the respect of her on her sides to the to");
        let decode = "from the respect paid her on all sides she seemed like a queen";
        assert_eq!(
            step(&mut p, decode),
            Some(("From the respect of her on her sides to the to".into(), "a queen".into()))
        );
        let (stable, tentative) = step(&mut p, &format!("{decode}, and")).unwrap();
        // "queen" became "queen,": not the same word, so it stays tentative.
        assert_eq!(stable, "From the respect of her on her sides to the to a");
        assert_eq!(tentative, "queen, and");
    }
}
