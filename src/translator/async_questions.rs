//! Codex's `request_user_input_async`: a question that does not stop the turn.
//!
//! Codex answers the tool call itself (`{"accepted": true}`) and records the
//! questions as an `agentMessage` item with `delivery: "async"` and
//! `questions: [{title, options?}]`; its `text` is only a fallback (each title
//! with its options as a Markdown list). Codex's own clients draw the
//! questions as a card and send the answer as the person's next message, in
//! the envelope Codex's model reads (`<send_user_message_question_reply>`,
//! codex-rs `tui/src/async_question_reply.rs`), with each question's stable id
//! `["request_user_input_async", <item id>, <index>]`.
//!
//! Here the questions become a `session/request_permission` the client draws
//! as its question card (`rawInput.questions` in the Codex user-input shape,
//! `_meta.codexAppServer.delivery: "async"`), while the turn goes on. The
//! client's answer (`_meta.updatedInput.answers`, `{id: {answers: [..]}}`) goes
//! to Codex as that envelope: steered into the running turn, or as a turn of
//! its own when the thread is idle. Skip or a cancel sends nothing. A prompt of
//! the person's that starts a new turn expires the questions still open, as in
//! Codex's own client (the card is withdrawn with `$/cancel_request`).

use super::*;
use crate::content;

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// The tool whose questions these are; part of each question's id.
pub(super) const TOOL: &str = "request_user_input_async";
/// The envelope Codex's model reads an answer in.
const REPLY_START: &str = "<send_user_message_question_reply>";
const REPLY_END: &str = "</send_user_message_question_reply>";
/// Codex bounds each model-authored field of the envelope to this many bytes.
const MAX_FIELD_BYTES: usize = 512;
/// The option ids of the card.
pub(super) const ANSWER: &str = "answer";
pub(super) const SKIP: &str = "skip";

/// An open async question card: what its answer needs.
#[derive(Debug, Clone)]
pub(super) struct AsyncAsk {
    pub(super) thread: String,
    /// The `agentMessage` item that holds the questions.
    pub(super) item: String,
    questions: Vec<Value>,
}

/// Keep the card until Codex accepts the reply, so a refusal can be retried.
#[derive(Debug, Clone)]
pub(super) struct Reply {
    ask: AsyncAsk,
    answers: Vec<Value>,
}

/// Whether an `agentMessage` item is an async question: its questions, if so.
pub(super) fn questions(item: &Value) -> Option<&Vec<Value>> {
    if s(item, "delivery") != Some("async") {
        return None;
    }
    item.get("questions").and_then(Value::as_array).filter(|q| titled_questions(q).next().is_some())
}

// cmux omits blank prompts. Keep the original indices for Codex's question ids.
fn titled_questions(questions: &[Value]) -> impl Iterator<Item = (usize, &Value, &str)> {
    questions.iter().enumerate().filter_map(|(index, question)| {
        let title = s(question, "title").filter(|title| !title.trim().is_empty())?;
        Some((index, question, title))
    })
}

/// The card's id of the question at `index`.
fn card_id(index: usize) -> String {
    format!("q{index}")
}

/// Codex's id of the question at `index` of `item`.
pub(super) fn question_item_id(item: &str, index: usize) -> String {
    json!([TOOL, item, index]).to_string()
}

fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A model-authored field: JSON, with `$` and `@` escaped so Codex reads no
/// mention or skill in it. The person's own answer is left as written.
fn model_field(value: &str) -> String {
    json!(value).to_string().replace('$', r"\u0024").replace('@', r"\u0040")
}

/// One envelope entry: `{answer, question, questionItemId}`.
pub(super) fn reply_entry(item: &str, index: usize, title: &str, answer: &str) -> Value {
    json!({"answer": answer, "question": title, "questionItemId": question_item_id(item, index)})
}

/// The envelope for `entries`, as Codex's clients write it.
pub(super) fn render(entries: &[Value]) -> String {
    let rendered: Vec<String> = entries
        .iter()
        .map(|e| {
            let id = s(e, "questionItemId").unwrap_or("");
            let id = if id.len() <= MAX_FIELD_BYTES { id } else { "" };
            let question = cut(s(e, "question").unwrap_or(""), MAX_FIELD_BYTES).replace('\r', " ");
            let answer = json!(s(e, "answer").unwrap_or(""));
            format!(
                r#"{{"answer":{answer},"question":{},"questionItemId":{}}}"#,
                model_field(&question),
                model_field(id)
            )
        })
        .collect();
    format!("{REPLY_START}\n[{}]\n{REPLY_END}", rendered.join(","))
}

/// An answer envelope as the person reads it: each question quoted, then its
/// answer. None for any other text.
pub(super) fn display(text: &str) -> Option<String> {
    let entries = reply_entries(text)?;
    let shown: Vec<String> = entries
        .iter()
        .filter_map(|e| {
            let question = s(e, "question")?;
            let quoted: Vec<String> = question.lines().map(|l| format!("> {l}")).collect();
            Some(format!("{}\n\n{}", quoted.join("\n"), s(e, "answer").unwrap_or("")))
        })
        .collect();
    (!shown.is_empty()).then(|| shown.join("\n\n"))
}

fn reply_entries(text: &str) -> Option<Vec<Value>> {
    let body = text.trim().strip_prefix(REPLY_START)?.strip_suffix(REPLY_END)?;
    let entries = match serde_json::from_str::<Value>(body).ok()? {
        Value::Array(list) => list,
        one @ Value::Object(_) => vec![one],
        _ => return None,
    };
    Some(entries)
}

/// A steered answer resolves just the items it names.
pub(super) fn answered_items(text: &str) -> Option<Vec<String>> {
    let entries = reply_entries(text)?;
    if entries.is_empty() {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            let (tool, item, _): (String, String, usize) = serde_json::from_str(s(entry, "questionItemId")?).ok()?;
            (tool == TOOL).then_some(item)
        })
        .collect()
}

impl State {
    /// An async question item arrived: ask the client, and leave the turn alone.
    pub(super) fn ask_async(&mut self, sid: &str, item_id: &str, questions: &[Value], out: &mut Vec<Out>) {
        if self.async_asks.values().any(|ask| ask.thread == sid && ask.item == item_id) {
            return;
        }
        let mut titles = Vec::new();
        let mut card = Vec::new();
        for (index, q, title) in titled_questions(questions) {
            let options: Vec<Value> = q
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|o| !o.trim().is_empty())
                .map(|label| json!({"label": label}))
                .collect();
            // Every async question takes a typed answer too (Codex's clients always offer one).
            card.push(json!({
                "id": card_id(index),
                "question": title,
                "isOther": true,
                "isSecret": false,
                "options": if options.is_empty() { Value::Null } else { Value::Array(options) },
            }));
            titles.push(title);
        }
        let title = match titles.as_slice() {
            [one] => format!("Question: {one}"),
            many => format!("Questions: {}", many.join(" / ")),
        };
        let call = json!({
            "toolCallId": item_id,
            "kind": "other",
            "title": title,
            "status": "pending",
            "rawInput": {"questions": card},
            "_meta": {"codexAppServer": {"question": true, "delivery": "async", "itemId": item_id}},
        });
        let cid = self.client_id();
        self.async_asks.insert(
            key(&cid),
            AsyncAsk { thread: sid.to_owned(), item: item_id.to_owned(), questions: questions.to_vec() },
        );
        let params = json!({
            "sessionId": sid,
            "toolCall": call,
            "options": [
                {"optionId": ANSWER, "name": "Answer", "kind": "allow_once"},
                {"optionId": SKIP, "name": "Skip", "kind": "reject_once"},
            ],
        });
        out.push(Out::Client(request(cid, "session/request_permission", params)));
    }

    /// The client answered an async question card. True when `id` was one.
    pub(super) fn async_answer(&mut self, id: &Value, msg: &Value, out: &mut Vec<Out>) -> bool {
        let Some(ask) = self.async_asks.remove(&key(id)) else { return false };
        let outcome = msg.pointer("/result/outcome");
        let answered = outcome.and_then(|o| s(o, "outcome")) == Some("selected")
            && outcome.and_then(|o| s(o, "optionId")) == Some(ANSWER);
        let Some(answers) = client::updated_answers(msg).filter(|_| answered) else {
            if let Some(t) = self.threads.get_mut(&ask.thread) {
                t.dismissed_asks.insert(ask.item);
            }
            return true;
        };
        let entries: Option<Vec<_>> = titled_questions(&ask.questions)
            .map(|(index, _, title)| {
                let given = client::answer_values(answers, &card_id(index))?;
                let words: Vec<_> = given.iter().filter_map(Value::as_str).collect();
                Some(reply_entry(&ask.item, index, title, &words.join(", ")))
            })
            .collect();
        if let Some(entries) = entries {
            let thread = ask.thread.clone();
            self.deliver_answers(&thread, vec![Reply { ask, answers: entries }], out);
        } else {
            self.ask_async(&ask.thread, &ask.item, &ask.questions, out);
        }
        true
    }

    /// Answers go to Codex: into the running turn, after the one starting, or
    /// as a turn of their own.
    pub(super) fn deliver_answers(&mut self, sid: &str, entries: Vec<Reply>, out: &mut Vec<Out>) {
        let Some(t) = self.threads.get_mut(sid) else { return };
        if let Some(turn) = t.turn.clone() {
            let input = answer_input(&entries);
            let params = json!({"threadId": sid, "expectedTurnId": turn, "input": input});
            let pending = Pending::AnswerSteer { thread: sid.to_owned(), turn, entries };
            return out.push(self.send(pending, "turn/steer", params));
        }
        if t.busy() {
            t.queued_answers.extend(entries);
            return;
        }
        self.start_answer_turn(sid, entries, out);
    }

    fn start_answer_turn(&mut self, sid: &str, entries: Vec<Reply>, out: &mut Vec<Out>) {
        let input = answer_input(&entries);
        let params = self.turn_params(sid, json!(input));
        let Some(t) = self.threads.get_mut(sid) else { return };
        t.starting = true;
        t.cancel_pending = false;
        t.command_turn = false;
        t.usage_at_start = t.usage.clone();
        out.push(self.send(Pending::AnswerStart { thread: sid.to_owned(), entries }, "turn/start", params));
    }

    /// Answers that waited for a turn: steered into the one that just started.
    pub(super) fn steer_queued_answers(&mut self, sid: &str, out: &mut Vec<Out>) {
        let Some(t) = self.threads.get_mut(sid) else { return };
        if t.queued_answers.is_empty() || t.turn.is_none() {
            return;
        }
        let entries = std::mem::take(&mut t.queued_answers);
        self.deliver_answers(sid, entries, out);
    }

    /// Answers that waited for a turn to end: a turn of their own now that the thread is idle.
    pub(super) fn start_queued_answers(&mut self, out: &mut Vec<Out>) {
        let ready: Vec<String> = self
            .threads
            .iter()
            .filter(|(_, t)| !t.queued_answers.is_empty() && !t.busy())
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in ready {
            let entries = self.threads.get_mut(&sid).map(|t| std::mem::take(&mut t.queued_answers)).unwrap_or_default();
            self.start_answer_turn(&sid, entries, out);
        }
    }

    /// A steer of answers was refused: the turn ended or moved on.
    pub(super) fn answer_steer_failed(&mut self, sid: &str, steered: &str, entries: Vec<Reply>, out: &mut Vec<Out>) {
        let Some(t) = self.threads.get_mut(sid) else { return };
        if t.turn.as_deref() == Some(steered) {
            // Codex still names that turn: the answers wait for it to end.
            t.queued_answers.extend(entries);
            return;
        }
        self.deliver_answers(sid, entries, out);
    }

    /// A refused start must not immediately restart itself through start_queued_answers.
    pub(super) fn answer_start_failed(&mut self, sid: &str, entries: Vec<Reply>, busy: bool, out: &mut Vec<Out>) {
        let Some(t) = self.threads.get_mut(sid) else { return };
        t.starting = false;
        t.applied_mode.clear();
        if busy && t.turn.is_some() {
            return self.deliver_answers(sid, entries, out);
        }
        for reply in entries {
            self.ask_async(sid, &reply.ask.item, &reply.ask.questions, out);
        }
    }

    /// The start response and notification can arrive in either order. Only the first
    /// confirms a normal prompt. A refused prompt or a turn of answers leaves cards open.
    pub(super) fn expire_on_prompt_start(&mut self, sid: &str, out: &mut Vec<Out>) {
        if self.threads.get(sid).is_some_and(|t| t.starting && t.prompt.is_some() && !t.command_turn) {
            self.reconcile_async_asks(sid, &HashSet::new(), out);
        }
    }

    pub(super) fn reconcile_async_asks(&mut self, sid: &str, open: &HashSet<&str>, out: &mut Vec<Out>) {
        let gone: Vec<String> = self
            .async_asks
            .iter()
            .filter(|(_, a)| a.thread == sid && !open.contains(a.item.as_str()))
            .map(|(k, _)| k.clone())
            .collect();
        for k in gone {
            self.async_asks.remove(&k);
            let id: Value = serde_json::from_str(&k).unwrap_or(Value::String(k));
            out.push(Out::Client(notification("$/cancel_request", json!({"requestId": id}))));
        }
    }

    /// A closed session's cards: nothing will answer them.
    pub(super) fn drop_async_asks(&mut self, family: &[String]) {
        self.async_asks.retain(|_, a| !family.contains(&a.thread));
    }
}

/// The `turn/start` or `turn/steer` input of `entries`: one text item, the envelope.
fn answer_input(replies: &[Reply]) -> Vec<Value> {
    let entries: Vec<_> = replies.iter().flat_map(|reply| reply.answers.iter().cloned()).collect();
    content::user_input(&[json!({"type": "text", "text": render(&entries)})], false)
}
