//! Chat, questions and polls for one room.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use meetkit_protocol::{ChatMessage, Poll, Question, now_ms};

use crate::{FxHashMap, FxHashSet, new_id};

const CHAT_HISTORY: usize = 200;
const MAX_CHAT_CHARS: usize = 4_000;
const MAX_QUESTIONS: usize = 1_000;
const MAX_QUESTION_CHARS: usize = 1_000;
const MAX_POLLS: usize = 100;

/// Allows short bursts, then a steady rate. Stops one person flooding a room.
#[derive(Debug)]
pub struct RateLimit {
    tokens: f32,
    burst: f32,
    per_second: f32,
    last: Instant,
}

impl RateLimit {
    pub fn new(burst: f32, per_second: f32) -> Self {
        Self { tokens: burst, burst, per_second, last: Instant::now() }
    }
    pub fn allow(&mut self, now: Instant) -> bool {
        let gained = now.saturating_duration_since(self.last).as_secs_f32() * self.per_second;
        self.tokens = (self.tokens + gained).min(self.burst);
        self.last = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[derive(Default)]
pub struct Social {
    chat: VecDeque<ChatMessage>,
    last_chat: FxHashMap<String, Instant>,
    questions: Vec<StoredQuestion>,
    polls: Vec<StoredPoll>,
}

struct StoredQuestion {
    question: Question,
    anonymous: bool,
    voters: FxHashSet<String>,
}

struct StoredPoll {
    poll: Poll,
    live_results: bool,
    votes: FxHashMap<String, Vec<u32>>,
}

fn clean(text: &str, max: usize, what: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("{what} is empty"));
    }
    if text.chars().count() > max {
        return Err(format!("{what} is longer than {max} characters"));
    }
    Ok(text.to_owned())
}

impl Social {
    pub fn add_chat(
        &mut self,
        from: &str,
        from_name: &str,
        text: &str,
        to: Option<String>,
        slow_mode: u32,
        now: Instant,
    ) -> Result<ChatMessage, String> {
        let text = clean(text, MAX_CHAT_CHARS, "message")?;
        if slow_mode > 0 {
            let wait = Duration::from_secs(slow_mode as u64);
            if self.last_chat.get(from).is_some_and(|t| now.duration_since(*t) < wait) {
                return Err(format!("slow mode is on: one message every {slow_mode} seconds"));
            }
        }
        self.last_chat.insert(from.to_owned(), now);
        let m = ChatMessage {
            id: new_id("MS"),
            from: from.to_owned(),
            from_name: from_name.to_owned(),
            text,
            sent_at: now_ms(),
            to,
        };
        self.chat.push_back(m.clone());
        if self.chat.len() > CHAT_HISTORY {
            self.chat.pop_front();
        }
        Ok(m)
    }

    pub fn delete_chat(&mut self, id: &str) -> Result<(), String> {
        let at = self.chat.iter().position(|m| m.id == id).ok_or("message not found")?;
        self.chat.remove(at);
        Ok(())
    }

    /// What `identity` may see, private messages included.
    pub fn chat_for(&self, identity: &str) -> Vec<ChatMessage> {
        let visible =
            |m: &&ChatMessage| m.to.as_deref().is_none_or(|to| to == identity || m.from == identity);
        self.chat.iter().filter(visible).cloned().collect()
    }

    pub fn ask(
        &mut self,
        from: &str,
        from_name: &str,
        text: &str,
        anonymous: bool,
    ) -> Result<String, String> {
        let text = clean(text, MAX_QUESTION_CHARS, "question")?;
        if self.questions.len() >= MAX_QUESTIONS {
            return Err("too many questions".into());
        }
        let id = new_id("QU");
        self.questions.push(StoredQuestion {
            question: Question {
                id: id.clone(),
                text,
                from: Some(from.to_owned()),
                from_name: Some(from_name.to_owned()),
                asked_at: now_ms(),
                upvotes: 0,
                answered: false,
                answer: None,
            },
            anonymous,
            voters: Default::default(),
        });
        Ok(id)
    }

    pub fn upvote(&mut self, who: &str, id: &str, up: bool) -> Result<(), String> {
        let q = self.question_mut(id)?;
        if up {
            q.voters.insert(who.to_owned());
        } else {
            q.voters.remove(who);
        }
        q.question.upvotes = q.voters.len() as u32;
        Ok(())
    }

    pub fn answer(&mut self, id: &str, answer: Option<String>) -> Result<(), String> {
        let answer = answer.map(|a| clean(&a, MAX_CHAT_CHARS, "answer")).transpose()?;
        let q = self.question_mut(id)?;
        q.question.answered = true;
        q.question.answer = answer;
        Ok(())
    }

    pub fn dismiss(&mut self, id: &str) -> Result<(), String> {
        let at = self.questions.iter().position(|q| q.question.id == id);
        self.questions.remove(at.ok_or("question not found")?);
        Ok(())
    }

    fn question_mut(&mut self, id: &str) -> Result<&mut StoredQuestion, String> {
        self.questions.iter_mut().find(|q| q.question.id == id).ok_or("question not found".into())
    }

    /// Moderators see who asked an anonymous question. Nobody else does.
    pub fn question(&self, id: &str, moderator: bool) -> Option<Question> {
        self.questions.iter().find(|q| q.question.id == id).map(|q| q.view(moderator))
    }

    pub fn questions(&self, moderator: bool) -> Vec<Question> {
        self.questions.iter().map(|q| q.view(moderator)).collect()
    }

    pub fn create_poll(
        &mut self,
        question: &str,
        options: &[String],
        multiple: bool,
        live_results: bool,
    ) -> Result<String, String> {
        if self.polls.len() >= MAX_POLLS {
            return Err("too many polls".into());
        }
        if !(2..=20).contains(&options.len()) {
            return Err("a poll needs 2 to 20 options".into());
        }
        let options =
            options.iter().map(|o| clean(o, 200, "option")).collect::<Result<Vec<_>, _>>()?;
        let id = new_id("PO");
        self.polls.push(StoredPoll {
            poll: Poll {
                id: id.clone(),
                question: clean(question, 500, "question")?,
                multiple,
                open: true,
                results: Some(vec![0; options.len()]),
                options,
                voters: 0,
            },
            live_results,
            votes: Default::default(),
        });
        Ok(id)
    }

    /// Voting again replaces the earlier vote.
    pub fn vote(&mut self, who: &str, id: &str, choices: &[u32]) -> Result<(), String> {
        let p = self.polls.iter_mut().find(|p| p.poll.id == id).ok_or("poll not found")?;
        if !p.poll.open {
            return Err("this poll is closed".into());
        }
        let mut choices = choices.to_vec();
        choices.sort_unstable();
        choices.dedup();
        if choices.iter().any(|c| *c as usize >= p.poll.options.len()) {
            return Err("no such option".into());
        }
        if choices.len() > 1 && !p.poll.multiple {
            return Err("only one choice is allowed".into());
        }
        if choices.is_empty() {
            p.votes.remove(who);
        } else {
            p.votes.insert(who.to_owned(), choices);
        }
        let mut totals = vec![0; p.poll.options.len()];
        for c in p.votes.values().flatten() {
            totals[*c as usize] += 1;
        }
        p.poll.results = Some(totals);
        p.poll.voters = p.votes.len() as u32;
        Ok(())
    }

    pub fn close_poll(&mut self, id: &str) -> Result<(), String> {
        let p = self.polls.iter_mut().find(|p| p.poll.id == id).ok_or("poll not found")?;
        p.poll.open = false;
        Ok(())
    }

    pub fn poll(&self, id: &str, moderator: bool) -> Option<Poll> {
        self.polls.iter().find(|p| p.poll.id == id).map(|p| p.view(moderator))
    }

    pub fn polls(&self, moderator: bool) -> Vec<Poll> {
        self.polls.iter().map(|p| p.view(moderator)).collect()
    }
}

impl StoredQuestion {
    fn view(&self, moderator: bool) -> Question {
        let mut q = self.question.clone();
        if self.anonymous && !moderator {
            q.from = None;
            q.from_name = None;
        }
        q
    }
}

impl StoredPoll {
    fn view(&self, moderator: bool) -> Poll {
        let mut p = self.poll.clone();
        if p.open && !self.live_results && !moderator {
            p.results = None;
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_messages_stay_private() {
        let mut s = Social::default();
        let now = Instant::now();
        s.add_chat("a", "A", "hi all", None, 0, now).unwrap();
        s.add_chat("a", "A", "psst", Some("b".into()), 0, now).unwrap();
        assert_eq!(s.chat_for("a").len(), 2);
        assert_eq!(s.chat_for("b").len(), 2);
        assert_eq!(s.chat_for("c").len(), 1);
    }

    #[test]
    fn slow_mode_and_limits() {
        let mut s = Social::default();
        let now = Instant::now();
        s.add_chat("a", "A", "1", None, 10, now).unwrap();
        assert!(s.add_chat("a", "A", "2", None, 10, now + Duration::from_secs(3)).is_err());
        s.add_chat("b", "B", "2", None, 10, now + Duration::from_secs(3)).unwrap();
        s.add_chat("a", "A", "3", None, 10, now + Duration::from_secs(11)).unwrap();
        assert!(s.add_chat("a", "A", "   ", None, 0, now).is_err());
        assert!(s.add_chat("a", "A", &"x".repeat(4_001), None, 0, now).is_err());

        let mut r = RateLimit::new(2.0, 1.0);
        let t = Instant::now();
        assert!(r.allow(t) && r.allow(t) && !r.allow(t));
        assert!(r.allow(t + Duration::from_millis(1_100)));
    }

    #[test]
    fn anonymous_questions_hide_the_author_from_the_audience() {
        let mut s = Social::default();
        let id = s.ask("a", "A", "why?", true).unwrap();
        assert_eq!(s.question(&id, false).unwrap().from, None);
        assert_eq!(s.question(&id, true).unwrap().from.as_deref(), Some("a"));
        s.upvote("b", &id, true).unwrap();
        s.upvote("b", &id, true).unwrap();
        assert_eq!(s.question(&id, false).unwrap().upvotes, 1);
        s.upvote("b", &id, false).unwrap();
        assert_eq!(s.question(&id, false).unwrap().upvotes, 0);
    }

    #[test]
    fn poll_votes_are_counted_once_and_hidden_until_closed() {
        let mut s = Social::default();
        let options = ["yes".to_string(), "no".to_string()];
        let id = s.create_poll("ok?", &options, false, false).unwrap();
        s.vote("a", &id, &[0]).unwrap();
        s.vote("a", &id, &[1]).unwrap();
        s.vote("b", &id, &[1]).unwrap();
        assert!(s.vote("c", &id, &[0, 1]).is_err());
        assert!(s.vote("c", &id, &[2]).is_err());
        assert_eq!(s.poll(&id, false).unwrap().results, None);
        assert_eq!(s.poll(&id, true).unwrap().results, Some(vec![0, 2]));
        s.close_poll(&id).unwrap();
        assert_eq!(s.poll(&id, false).unwrap().results, Some(vec![0, 2]));
        assert!(s.vote("c", &id, &[0]).is_err());
    }
}
