//! ACP client -> app-server.

use super::commands;
use super::suggestions;
use super::*;
use crate::content;

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

impl State {
    pub(super) fn client(&mut self, msg: &Value, out: &mut Vec<Out>) {
        let method = s(msg, "method");
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match (method, id) {
            // A response to a request we sent the client (a permission).
            (None, Some(id)) => self.client_answer(&id, msg, out),
            (Some("initialize"), Some(id)) => {
                if let Some(e) = &self.init_failed {
                    out.push(Out::Client(err(&id, INTERNAL, e.clone())));
                } else if self.initialized {
                    out.push(Out::Client(ok(&id, self.initialize_result())));
                } else {
                    self.waiting_init.push(id);
                }
            }
            (Some(_), _) if !self.initialized => {
                if let (Some(e), Some(id)) = (&self.init_failed, msg.get("id")) {
                    out.push(Out::Client(err(id, INTERNAL, e.clone())));
                } else {
                    self.queued.push(msg.clone());
                }
            }
            (Some(m), Some(id)) => self.client_request(m, id, params, out),
            (Some(m), None) => self.client_notification(m, params, out),
            (None, None) => {}
        }
    }

    pub(super) fn initialize_result(&self) -> Value {
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "audio": self.audio_input(), "embeddedContext": true},
                "mcpCapabilities": {"http": true, "sse": false},
                "sessionCapabilities": {"fork": {}, "resume": {}, "list": {}, "close": {}},
            },
            "agentInfo": {"name": "cmux-codex-acp", "title": "Codex", "version": env!("CARGO_PKG_VERSION")},
            "authMethods": [],
            "_meta": {
                "steering": {"supported": true},
                "codexAppServer": {"userAgent": self.user_agent, "testedVersion": crate::CODEX_TESTED_VERSION},
            },
        })
    }

    /// Runs the client messages that waited for the server's `initialize`.
    pub(super) fn drain_queued(&mut self, out: &mut Vec<Out>) {
        for id in std::mem::take(&mut self.waiting_init) {
            out.push(Out::Client(ok(&id, self.initialize_result())));
        }
        for m in std::mem::take(&mut self.queued) {
            self.client(&m, out);
        }
    }

    fn client_request(&mut self, method: &str, id: Value, p: Value, out: &mut Vec<Out>) {
        match method {
            "authenticate" => out.push(Out::Client(ok(&id, json!({})))),
            "session/new" | "session/load" | "session/resume" | "session/fork" => {
                self.client_request_session(method, id, p, out)
            }
            "session/list" => {
                let mut params = json!({"limit": 50});
                if let Some(cwd) = p.get("cwd").filter(|c| c.is_string()) {
                    params["cwd"] = cwd.clone();
                }
                if let Some(c) = p.get("cursor").filter(|c| c.is_string()) {
                    params["cursor"] = c.clone();
                }
                out.push(self.send(Pending::ThreadList { client: id }, "thread/list", params));
            }
            "session/close" => {
                let Some(sid) = s(&p, "sessionId").map(str::to_owned) else {
                    return out.push(Out::Client(err(&id, INVALID_PARAMS, "sessionId is required")));
                };
                // A running turn ends first: its prompt is answered, its
                // approvals are withdrawn, and Codex is told to stop.
                self.cancel(&sid, out);
                let family = self.family(&sid);
                let withdrawn: Vec<String> =
                    self.asked.iter().filter(|(_, a)| family.contains(&a.thread)).map(|(k, _)| k.clone()).collect();
                for k in withdrawn {
                    if let Some(a) = self.asked.remove(&k) {
                        out.push(Out::Server(ok(&a.server_id, cancelled_answer(&a))));
                    }
                }
                self.drop_async_asks(&family);
                // Its prediction forks stop now, not when they finish.
                for tid in &family {
                    self.clear_suggestion(tid, out);
                }
                for tid in &family {
                    if let Some(mut t) = self.threads.remove(tid) {
                        if let Some(prompt) = t.prompt.take() {
                            out.push(Out::Client(ok(&prompt, json!({"stopReason": "cancelled"}))));
                        }
                        for (steer, _) in t.queued_steers.drain(..) {
                            out.push(Out::Client(err(&steer, INTERNAL, crate::STEER_NO_TURN)));
                        }
                    }
                }
                out.push(self.send(Pending::Ack { client: id }, "thread/unsubscribe", json!({"threadId": sid})));
            }
            "session/prompt" => self.prompt(id, &p, out),
            "session/set_mode" => {
                let (Some(sid), Some(mode)) = (s(&p, "sessionId"), s(&p, "modeId")) else {
                    return out.push(Out::Client(err(&id, INVALID_PARAMS, "sessionId and modeId are required")));
                };
                match self.set_mode(sid, mode, out) {
                    Ok(()) => {
                        out.push(Out::Client(ok(&id, json!({}))));
                        out.push(update(sid, json!({"sessionUpdate": "current_mode_update", "currentModeId": mode})));
                        out.push(update(
                            sid,
                            json!({"sessionUpdate": "config_option_update", "configOptions": self.config_options(sid)}),
                        ));
                    }
                    Err(e) => out.push(Out::Client(err(&id, INVALID_PARAMS, e))),
                }
            }
            "session/set_model" => {
                let (Some(sid), Some(model)) = (s(&p, "sessionId"), s(&p, "modelId")) else {
                    return out.push(Out::Client(err(&id, INVALID_PARAMS, "sessionId and modelId are required")));
                };
                match self.set_option(sid, "model", model) {
                    Ok(()) => {
                        out.push(Out::Client(ok(&id, json!({}))));
                        out.push(update(
                            sid,
                            json!({"sessionUpdate": "config_option_update", "configOptions": self.config_options(sid)}),
                        ));
                    }
                    Err(e) => out.push(Out::Client(err(&id, INVALID_PARAMS, e))),
                }
            }
            "session/set_config_option" => {
                let (Some(sid), Some(config_id)) = (s(&p, "sessionId"), s(&p, "configId")) else {
                    return out.push(Out::Client(err(&id, INVALID_PARAMS, "sessionId and configId are required")));
                };
                let value = match p.get("value") {
                    Some(Value::String(v)) => v.clone(),
                    Some(Value::Bool(b)) => b.to_string(),
                    _ => return out.push(Out::Client(err(&id, INVALID_PARAMS, "value must be a string"))),
                };
                if config_id == commands::COLLABORATION {
                    let result = if value != commands::PLAN && value != commands::DEFAULT_COLLABORATION {
                        Err(format!("unknown collaboration mode {value:?}"))
                    } else if !self.threads.contains_key(sid) {
                        Err(format!("unknown session {sid}"))
                    } else {
                        Ok(())
                    };
                    match result {
                        // Answered once Codex took it (`collab_done`).
                        Ok(()) => self.set_collaboration(sid, &value, id, commands::CollabThen::Config, out),
                        Err(e) => out.push(Out::Client(err(&id, INVALID_PARAMS, e))),
                    }
                    return;
                }
                let result = if config_id == "mode" {
                    self.set_mode(sid, &value, out)
                } else if config_id == suggestions::OPTION {
                    self.set_suggestions(sid, &value, out)
                } else {
                    self.set_option(sid, config_id, &value)
                };
                match result {
                    Ok(()) => {
                        out.push(Out::Client(ok(&id, json!({"configOptions": self.config_options(sid)}))));
                        if config_id == "mode" {
                            out.push(update(
                                sid,
                                json!({"sessionUpdate": "current_mode_update", "currentModeId": value}),
                            ));
                        }
                    }
                    Err(e) => out.push(Out::Client(err(&id, INVALID_PARAMS, e))),
                }
            }
            other => out.push(Out::Client(err(&id, METHOD_NOT_FOUND, format!("method not found: {other}")))),
        }
    }

    fn client_notification(&mut self, method: &str, p: Value, out: &mut Vec<Out>) {
        if method == "session/cancel"
            && let Some(sid) = s(&p, "sessionId")
        {
            self.cancel(sid, out);
        }
    }

    /// A mode pick. Codex gets it at once (`apply_mode`): a review, a goal's
    /// turns or a plan's implementation started next runs in it too.
    fn set_mode(&mut self, sid: &str, mode: &str, out: &mut Vec<Out>) -> Result<(), String> {
        if config::mode(mode).is_none() {
            return Err(format!("unknown mode {mode:?}"));
        }
        let t = self.threads.get_mut(sid).ok_or_else(|| format!("unknown session {sid}"))?;
        t.mode = mode.to_owned();
        self.apply_mode(sid, out);
        Ok(())
    }

    /// A model or effort pick; it applies from the next turn on (Codex takes
    /// both per turn), including a turn started while one runs.
    fn set_option(&mut self, sid: &str, config_id: &str, value: &str) -> Result<(), String> {
        let models = self.models.clone();
        let t = self.threads.get_mut(sid).ok_or_else(|| format!("unknown session {sid}"))?;
        match config_id {
            "model" => {
                let (model, effort) = config::split_model(value, &models);
                t.model = model;
                if t.service_tier.as_deref().is_some_and(|tier| tier != crate::speed::STANDARD)
                    && models.iter().find(|m| m.id == t.model).is_none_or(|m| {
                        !m.service_tiers.iter().any(|tier| tier["value"].as_str() == t.service_tier.as_deref())
                    })
                {
                    t.service_tier = Some(crate::speed::STANDARD.into());
                }
                if let Some(e) = effort {
                    t.effort = e;
                }
                // An effort the new model lacks falls back to its default.
                if let Some(m) = models.iter().find(|m| m.id == t.model)
                    && t.effort != config::DEFAULT_EFFORT
                    && !m.efforts.iter().any(|(e, _)| *e == t.effort)
                {
                    t.effort = config::DEFAULT_EFFORT.into();
                }
                Ok(())
            }
            "reasoning_effort" | "effort" | "thought_level" => {
                t.effort = value.to_owned();
                Ok(())
            }
            "fast-mode" | "service_tier" => {
                if value != crate::speed::STANDARD
                    && !models
                        .iter()
                        .find(|m| m.id == t.model)
                        .is_some_and(|m| m.service_tiers.iter().any(|tier| tier["value"] == value))
                {
                    return Err(format!("service tier {value:?} is not offered by this model"));
                }
                t.service_tier = Some(value.into());
                Ok(())
            }
            other => Err(format!("unknown config option {other:?}")),
        }
    }

    fn thread_params(&self, p: &Value, mode: &str) -> Value {
        let m = config::mode(mode).unwrap_or(&config::MODES[2]);
        let mut params = json!({});
        self.session_mode(m, "sandbox", &mut params);
        if let Some(cwd) = p.get("cwd").filter(|c| c.is_string()) {
            params["cwd"] = cwd.clone();
        }
        let servers = config::mcp_config(p.get("mcpServers"), p.get("cwd"));
        let servers = config::mcp_server_env(servers, p.pointer("/_meta/cmux/mcpServerEnv"));
        let servers = config::mcp_server_entry(servers, p.pointer("/_meta/cmux/mcpServerEntry"));
        self.thread_config(servers, &mut params);
        params
    }

    /// `_meta.cmux.generateTitle: false` on a session request: no generated title for it.
    fn wants_titles(&self, p: &Value) -> bool {
        self.opts.generate_titles && p.pointer("/_meta/cmux/generateTitle").and_then(Value::as_bool) != Some(false)
    }

    fn client_request_session(&mut self, method: &str, id: Value, p: Value, out: &mut Vec<Out>) {
        match method {
            "session/new" => self.session_new(id, &p, out),
            "session/load" => self.session_resume(id, &p, true, out),
            "session/resume" => self.session_resume(id, &p, false, out),
            _ => self.session_fork(id, &p, out),
        }
    }

    fn session_new(&mut self, id: Value, p: &Value, out: &mut Vec<Out>) {
        let mode = self.opts.default_mode.clone();
        let mut params = self.thread_params(p, &mode);
        if let Some(m) = &self.opts.model {
            params["model"] = json!(m);
        }
        let effort = self.opts.effort.clone().unwrap_or_else(|| config::DEFAULT_EFFORT.into());
        let titles = self.wants_titles(p);
        out.push(self.send(Pending::ThreadStart { client: id, mode, effort, titles }, "thread/start", params));
    }

    fn session_resume(&mut self, id: Value, p: &Value, replay: bool, out: &mut Vec<Out>) {
        let Some(sid) = s(p, "sessionId").map(str::to_owned) else {
            return out.push(Out::Client(err(&id, INVALID_PARAMS, "sessionId is required")));
        };
        let mode = self.threads.get(&sid).map(|t| t.mode.clone()).unwrap_or_else(|| self.opts.default_mode.clone());
        let mut params = self.thread_params(p, &mode);
        params["threadId"] = json!(sid);
        params["excludeTurns"] = json!(!replay);
        let titles = self.wants_titles(p);
        out.push(self.send(
            Pending::ThreadResume { client: id, session: sid, mode, replay, titles },
            "thread/resume",
            params,
        ));
    }

    fn session_fork(&mut self, id: Value, p: &Value, out: &mut Vec<Out>) {
        let Some(sid) = s(p, "sessionId").map(str::to_owned) else {
            return out.push(Out::Client(err(&id, INVALID_PARAMS, "sessionId is required")));
        };
        let mode = self.threads.get(&sid).map(|t| t.mode.clone()).unwrap_or_else(|| self.opts.default_mode.clone());
        let mut params = self.thread_params(p, &mode);
        params["threadId"] = json!(sid);
        params["excludeTurns"] = json!(true);
        if let Some(last) = p.pointer("/_meta/lastTurnId").filter(|v| v.is_string()) {
            params["lastTurnId"] = last.clone();
        }
        let titles = self.wants_titles(p);
        out.push(self.send(Pending::ThreadFork { client: id, mode, titles }, "thread/fork", params));
    }

    fn prompt(&mut self, id: Value, p: &Value, out: &mut Vec<Out>) {
        let Some(sid) = s(p, "sessionId").map(str::to_owned) else {
            return out.push(Out::Client(err(&id, INVALID_PARAMS, "sessionId is required")));
        };
        let blocks: Vec<Value> = p.get("prompt").and_then(Value::as_array).cloned().unwrap_or_default();
        let takes_audio = self.thread_takes_audio(&sid);
        let input = content::user_input(&blocks, takes_audio);
        let steer = p.pointer("/_meta/steer").and_then(Value::as_bool) == Some(true);
        let Some(t) = self.threads.get(&sid) else {
            return out.push(Out::Client(err(&id, INVALID_PARAMS, format!("unknown session {sid}"))));
        };
        // Audio for a model that does not take it is dropped. A prompt left
        // with nothing else is refused, and a prompt that is accepted tells the
        // client why it went out as text alone (a rejected one says nothing,
        // so its retry does not repeat the notice).
        let is_audio = |b: &Value| b.get("type").and_then(Value::as_str) == Some("audio");
        let dropped = !takes_audio && blocks.iter().any(is_audio);
        if dropped && blocks.iter().all(is_audio) {
            return out.push(Out::Client(err(&id, INVALID_PARAMS, crate::AUDIO_NOT_TAKEN)));
        }
        let notice = dropped.then(|| {
            update(
                &sid,
                json!({"sessionUpdate": "agent_message_chunk", "messageId": format!("audio-dropped-{id}"),
                    "content": {"type": "text", "text": crate::AUDIO_DROPPED}}),
            )
        });
        if steer {
            match (t.turn.clone(), t.starting) {
                (Some(turn), _) => {
                    out.extend(notice);
                    let params = json!({"threadId": sid, "expectedTurnId": turn, "input": input});
                    out.push(self.send(Pending::TurnSteer { client: id }, "turn/steer", params));
                }
                // The turn has no id yet: steer it once it has one.
                (None, true) => {
                    out.extend(notice);
                    self.threads.get_mut(&sid).expect("checked above").queued_steers.push((id, input));
                }
                (None, false) => out.push(Out::Client(err(&id, INTERNAL, crate::STEER_NO_TURN))),
            }
            return;
        }
        // A goal continuation has no outstanding ACP prompt. A normal message to that live
        // session is steering input, not a request to start a second turn.
        if t.prompt.is_none() && !t.starting && self.has_active_goal(&sid) {
            if let Some((name, rest)) = commands::parse(&blocks)
                && name == "goal"
                && matches!(rest.to_ascii_lowercase().as_str(), "pause" | "clear")
                && self.command(&id, &sid, &name, &rest, out)
            {
                return;
            }
            if let Some(turn) = self.threads.get(&sid).and_then(|t| t.turn.clone()) {
                out.extend(notice);
                return out.push(self.send(
                    Pending::TurnSteer { client: id },
                    "turn/steer",
                    json!({"threadId": sid, "expectedTurnId": turn, "input": input}),
                ));
            }
        }
        // A turn runs: the prompt waits for it and starts when the thread is idle
        // (`start_queued_prompts`), never refused.
        if self.threads.get(&sid).is_some_and(Thread::busy) {
            let t = self.threads.get_mut(&sid).expect("checked above");
            t.queued_prompts.push_back((id, p.clone()));
            return;
        }
        // The person wrote their next prompt: the suggestion for it is gone.
        self.clear_suggestion(&sid, out);
        if let Some((name, rest)) = commands::parse(&blocks)
            && self.command(&id, &sid, &name, &rest, out)
        {
            return;
        }
        out.extend(notice);
        // A new turn of the person's: the async questions still open are over.
        self.expire_async_asks(&sid, out);
        let params = self.turn_params(&sid, json!(input));
        let t = self.threads.get(&sid).expect("checked above");
        let usage = t.usage.clone();
        let first_title = commands::title_of(&blocks);
        let t = self.threads.get_mut(&sid).expect("checked above");
        if t.title == commands::TitleSource::Unset && t.prompt_title.is_none() {
            t.prompt_title = first_title;
        }
        t.prompt_text = commands::raw_text(&blocks);
        t.command_turn = false;
        t.plan = None;
        t.prompt = Some(id.clone());
        t.starting = true;
        t.cancel_pending = false;
        t.usage_at_start = usage;
        let input = params.get("input").cloned();
        out.push(self.send(Pending::TurnStart { client: id, thread: sid, input }, "turn/start", params));
    }

    /// A `turn/start`'s params for `sid`: its input, and the thread's model,
    /// effort and service tier. Approval and sandbox only when the mode
    /// changed (it then counts as applied): the app-server keeps them per
    /// thread, and a sandbox policy sent every turn would drop the user's own
    /// sandbox settings.
    pub(super) fn turn_params(&mut self, sid: &str, input: Value) -> Value {
        let mut params = json!({"threadId": sid, "input": input});
        let mode_changed = !self.mode_settled(sid);
        let Some(t) = self.threads.get(sid) else { return params };
        if mode_changed && let Some(mode) = config::mode(&t.mode) {
            self.session_mode(mode, "sandboxPolicy", &mut params);
        }
        if !t.model.is_empty() {
            params["model"] = json!(t.model);
        }
        if t.effort != config::DEFAULT_EFFORT && !t.effort.is_empty() {
            params["effort"] = json!(t.effort);
        }
        if let Some(tier) = &t.service_tier {
            params["serviceTier"] = json!(tier);
        }
        if mode_changed && let Some(t) = self.threads.get_mut(sid) {
            t.applied_mode = t.mode.clone();
        }
        params
    }

    /// Starts the prompts that waited for a turn, oldest first, on every thread that is idle
    /// now. One that starts a turn makes the thread busy again; the rest wait for that one.
    pub(super) fn start_queued_prompts(&mut self, out: &mut Vec<Out>) {
        let ready: Vec<String> = self
            .threads
            .iter()
            .filter(|(_, t)| !t.queued_prompts.is_empty() && !t.busy())
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in ready {
            while let Some(t) = self.threads.get_mut(&sid)
                && !t.busy()
                && let Some((id, params)) = t.queued_prompts.pop_front()
            {
                self.prompt(id, &params, out);
            }
        }
    }

    /// Interrupts the session's turn and its subagents' turns.
    pub(super) fn cancel(&mut self, sid: &str, out: &mut Vec<Out>) {
        // A Stop ends the prompts waiting behind the turn too.
        if let Some(t) = self.threads.get_mut(sid) {
            for (id, _) in t.queued_prompts.drain(..) {
                out.push(Out::Client(ok(&id, json!({"stopReason": "cancelled"}))));
            }
        }
        self.end_command_prompts(sid, "cancelled", out);
        // A recovery read must never deliver the message after cancellation.
        for pending in self.pending.values_mut() {
            if let Pending::GoalSend { client, thread, .. } | Pending::GoalSendCheck { client, thread, .. } = pending
                && thread == sid
            {
                out.push(Out::Client(ok(client, json!({"stopReason": "cancelled"}))));
                *pending = Pending::Ignore;
            }
        }
        // Work still waiting for the mode never starts.
        if let Some(t) = self.threads.get_mut(sid)
            && !t.after_mode.is_empty()
        {
            t.after_mode.clear();
            (t.starting, t.command_turn, t.compacting) = (false, false, false);
            if let Some(prompt) = t.prompt.take() {
                out.push(Out::Client(ok(&prompt, json!({"stopReason": "cancelled"}))));
            }
        }
        // A plan review still open: withdraw it, and the prompt ends cancelled.
        if let Some(t) = self.threads.get_mut(sid)
            && let Some((ask, _)) = t.plan_review.take()
        {
            out.push(Out::Client(notification("$/cancel_request", json!({"requestId": ask}))));
            if let Some(prompt) = t.prompt.take() {
                out.push(Out::Client(ok(&prompt, json!({"stopReason": "cancelled"}))));
            }
        }
        for tid in self.family(sid) {
            let Some(t) = self.threads.get_mut(&tid) else { continue };
            for (steer, _) in t.queued_steers.drain(..) {
                out.push(Out::Client(err(&steer, INTERNAL, crate::STEER_NO_TURN)));
            }
            match t.turn.clone() {
                Some(turn) => {
                    let params = json!({"threadId": tid, "turnId": turn});
                    out.push(self.send(Pending::Ignore, "turn/interrupt", params));
                }
                None if t.starting => t.cancel_pending = true,
                None => {}
            }
        }
    }

    /// The client answered a permission request.
    fn client_answer(&mut self, id: &Value, msg: &Value, out: &mut Vec<Out>) {
        if self.plan_answer(id, msg, out) || self.async_answer(id, msg, out) {
            return;
        }
        let Some(asked) = self.asked.remove(&key(id)) else { return };
        let outcome = msg.pointer("/result/outcome");
        let chosen = match outcome.and_then(|o| s(o, "outcome")) {
            Some("selected") => outcome.and_then(|o| s(o, "optionId")).map(str::to_owned),
            _ => None,
        };
        let decision = chosen
            .as_ref()
            .and_then(|c| asked.decisions.iter().find(|(o, _)| o == c).map(|(_, d)| d.clone()))
            .unwrap_or_else(|| asked.on_cancel.clone());
        let result = match (&asked.shape, updated_answers(msg)) {
            (Shape::Question { ids }, Some(given)) => {
                let valid = chosen.is_some_and(|id| asked.decisions.iter().any(|(opt, _)| *opt == id))
                    && given.as_object().is_some_and(|a| a.len() == ids.len())
                    && ids.iter().all(|id| answer_values(given, id).is_some());
                if valid { json!({"answers":given}) } else { json!({"answers":{}}) }
            }
            _ => answer(&asked, &decision),
        };
        out.push(Out::Server(ok(&asked.server_id, result)));
    }
}

/// ACP puts metadata beside the outcome. Older clients also nest it inside.
pub(super) fn updated_answers(msg: &Value) -> Option<&Value> {
    msg.pointer("/result/_meta/updatedInput")
        .or_else(|| msg.pointer("/result/outcome/_meta/updatedInput"))
        .map(|input| &input["answers"])
}

pub(super) fn answer_values<'a>(given: &'a Value, id: &str) -> Option<&'a [Value]> {
    let item = given.get(id)?.as_object()?;
    let values = item.get("answers")?.as_array()?;
    (item.len() == 1 && !values.is_empty() && values.iter().all(|v| v.as_str().is_some_and(|t| !t.trim().is_empty())))
        .then_some(values)
}

/// The app-server answer for a permission decision.
pub(super) fn answer(asked: &Asked, decision: &Value) -> Value {
    match &asked.shape {
        Shape::Decision => json!({"decision": decision}),
        Shape::Whole => decision.clone(),
        Shape::Permissions { asked: profile } => match decision.as_str() {
            Some("session") => json!({"permissions": profile, "scope": "session"}),
            Some("turn") => json!({"permissions": profile, "scope": "turn"}),
            _ => json!({"permissions": {}, "scope": "turn"}),
        },
        Shape::Question { ids } => match (ids.as_slice(), decision.as_str()) {
            ([id], Some(label)) if !label.is_empty() => json!({"answers": {id.clone(): {"answers": [label]}}}),
            _ => json!({"answers": {}}),
        },
    }
}

/// The answer for an approval nobody will give (a closed session).
pub(super) fn cancelled_answer(asked: &Asked) -> Value {
    answer(asked, &asked.on_cancel)
}
