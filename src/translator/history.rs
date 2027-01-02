//! `session/load`: a resumed thread's stored turns, replayed as the session
//! updates they produced.

use super::*;
use crate::{content, items};

impl State {
    pub(super) fn replay(&mut self, sid: &str, turns: Option<&Value>, out: &mut Vec<Out>) {
        let turns = turns.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        // A reply can be steered into the same turn or start its own. Follow
        // those turns back to the last ordinary prompt, resolving ids individually.
        let mut open = HashSet::new();
        let mut answered = HashSet::new();
        'history: for turn in turns.iter().rev() {
            if !matches!(turn["status"].as_str(), Some("completed" | "inProgress")) {
                break;
            }
            let Some(items) = turn["items"].as_array() else { break };
            // A later user message steers this turn and does not start a new one.
            let first_user = items.iter().position(|item| item["type"] == "userMessage");
            let mut reply_turn = false;
            for (index, item) in items.iter().enumerate().rev() {
                if item["type"] == "userMessage" {
                    let replies = item["content"].as_array().and_then(|parts| match parts.as_slice() {
                        [one] => async_questions::answered_items(one["text"].as_str()?),
                        _ => None,
                    });
                    if let Some(ids) = replies {
                        answered.extend(ids);
                        reply_turn = true;
                    } else if Some(index) == first_user {
                        break 'history;
                    }
                } else if item["type"] == "agentMessage"
                    && let Some(id) = item["id"].as_str()
                    && !answered.contains(id)
                    && async_questions::questions(item).is_some()
                    && !self.threads.get(sid).is_some_and(|t| t.dismissed_asks.contains(id))
                {
                    open.insert(id);
                }
            }
            if !reply_turn {
                break;
            }
        }
        self.reconcile_async_asks(sid, &open, out);
        for turn in turns {
            for item in turn["items"].as_array().into_iter().flatten() {
                if let Some(id) = item["id"].as_str()
                    && open.contains(id)
                    && let Some(questions) = async_questions::questions(item)
                {
                    self.ask_async(sid, id, questions, out);
                } else {
                    self.replay_item(sid, item, out);
                }
            }
        }
    }

    fn replay_item(&mut self, sid: &str, item: &Value, out: &mut Vec<Out>) {
        let s = |k: &str| item.get(k).and_then(Value::as_str);
        match s("type").unwrap_or("") {
            "userMessage" => {
                for mut block in content::acp_blocks(item.get("content").unwrap_or(&Value::Null)) {
                    // An answer to async questions reads as the questions quoted and their answers.
                    if let Some(shown) =
                        block.get("text").and_then(Value::as_str).and_then(super::async_questions::display)
                    {
                        block["text"] = json!(shown);
                    }
                    out.push(update(sid, json!({"sessionUpdate": "user_message_chunk", "content": block})));
                }
            }
            "agentMessage" | "plan" => {
                if let Some(text) = s("text").filter(|t| !t.is_empty()) {
                    out.push(update(sid, json!({"sessionUpdate": "agent_message_chunk", "messageId": s("id"), "content": {"type": "text", "text": text}})));
                }
            }
            "reasoning" => {
                let summary: Vec<&str> = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                if !summary.is_empty() {
                    out.push(update(sid, json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": summary.join("\n\n")}})));
                }
            }
            // Subagents of the stored turns, so their sessions are known again.
            "subAgentActivity" => self.subagent_activity(sid, item, out),
            "hookPrompt" | "functionCallOutput" => {}
            "enteredReviewMode" | "exitedReviewMode" => {
                let verb = if s("type") == Some("enteredReviewMode") { "Entered" } else { "Exited" };
                let text = format!("{verb} review mode: {}", s("review").unwrap_or(""));
                out.push(update(
                    sid,
                    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
                ));
            }
            "contextCompaction" => {
                out.push(update(sid, json!({"sessionUpdate": "tool_call", "toolCallId": s("id"), "kind": "think", "title": "Compact conversation", "status": "completed", "_meta": {"contextCompaction": {"version": 1}}})));
            }
            "fileChange" => {
                // The files have changed since: the stored diff is the record
                // (no file reads for history).
                let diffs: Vec<Value> = item
                    .get("changes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        let path = c.get("path").and_then(Value::as_str).unwrap_or("");
                        let diff = c.get("diff").and_then(Value::as_str).unwrap_or("");
                        json!({"type": "content", "content": {"type": "text", "text": format!("{path}\n{diff}")}})
                    })
                    .collect();
                if let Some(mut f) = items::tool_fields(item, true, Some(&diffs)) {
                    f["sessionUpdate"] = json!("tool_call");
                    out.push(update(sid, f));
                }
            }
            _ => {
                if let Some(mut f) = items::tool_fields(item, true, None) {
                    f["sessionUpdate"] = json!("tool_call");
                    out.push(update(sid, f));
                }
            }
        }
    }
}
