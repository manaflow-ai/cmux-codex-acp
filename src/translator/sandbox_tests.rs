//! `read-only` runs in a permission profile with a deny entry, so a command a
//! Codex rule allows skips the prompt but not the sandbox. Every path that
//! starts work in a read-only session runs in that profile.

use super::*;

const CURRENT: &str = "acpmux/0.164.0 (Ubuntu 24.4.0; x86_64) unknown (acpmux; 1)";

fn server_requests(outs: &[Out], method: &str) -> Vec<Value> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Server(m) if m["method"] == method => Some(m.clone()),
            _ => None,
        })
        .collect()
}

fn server_request(outs: Vec<Out>, method: &str) -> Value {
    server_requests(&outs, method).pop().unwrap_or_else(|| panic!("no {method} sent: {outs:?}"))
}

/// A translator past `initialize` and `model/list` from an app-server whose
/// user agent is `user_agent`, new sessions starting in `mode`.
fn translator(user_agent: &str, mode: &str) -> Translator {
    let translator = Translator::new(Options { default_mode: mode.into(), ..Options::default() });
    let init = server_request(translator.start(), "initialize")["id"].clone();
    let list = server_request(
        translator.from_server(&json!({"jsonrpc": "2.0", "id": init, "result": {"userAgent": user_agent}})),
        "model/list",
    )["id"]
        .clone();
    translator.from_server(&json!({"jsonrpc": "2.0", "id": list, "result": {"data": []}}));
    translator
}

/// The id of the read-only profile a thread request defines (its
/// `permissions.<id>` config entry).
fn profile_of(params: &Value) -> String {
    let config = params["config"].as_object().unwrap_or_else(|| panic!("no config: {params}"));
    let ids: Vec<&str> = config.keys().filter_map(|k| k.strip_prefix("permissions.")).collect();
    assert_eq!(ids.len(), 1, "one profile: {params}");
    ids[0].to_owned()
}

/// The `thread/start` of a `session/new`, and the session once Codex answers
/// it, in the profile or sandbox it asked for.
fn new_session(translator: &Translator, mcp: Value) -> Value {
    let start = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": "/w", "mcpServers": mcp}})),
        "thread/start",
    );
    let params = &start["params"];
    let mut r = json!({"thread": {"id": "t", "cwd": "/w"}});
    if let Some(id) = params.get("permissions") {
        r["activePermissionProfile"] = json!({"id": id, "extends": ":read-only"});
        r["sandbox"] = json!({"type": "readOnly"});
    } else if params["sandbox"] == "read-only" {
        r["sandbox"] = json!({"type": "readOnly"});
    }
    translator.from_server(&json!({"jsonrpc": "2.0", "id": start["id"], "result": r}));
    params.clone()
}

/// What a `session/set_mode` sent the app-server.
fn set_mode(translator: &Translator, mode: &str) -> Vec<Out> {
    translator.from_client(&json!({"jsonrpc": "2.0", "id": 2, "method": "session/set_mode",
        "params": {"sessionId": "t", "modeId": mode}}))
}

/// What a prompt of `text` sent the app-server; the turn is then over.
fn prompt(translator: &Translator, text: &str) -> Vec<Out> {
    let outs = translator.from_client(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": "t", "prompt": [{"type": "text", "text": text}]}}));
    let mut state = translator.state.lock().unwrap();
    let t = state.threads.get_mut("t").expect("thread t");
    (t.starting, t.prompt, t.command_turn) = (false, None, false);
    outs
}

fn turn(translator: &Translator) -> Value {
    server_request(prompt(translator, "go"), "turn/start")["params"].clone()
}

fn assert_defines_profile(params: &Value, id: &str) {
    let profile = &params["config"][format!("permissions.{id}")];
    assert_eq!(profile["extends"], ":read-only", "profile: {params}");
    let filesystem = profile["filesystem"].as_object().expect("the profile's filesystem entries");
    assert!(filesystem.values().any(|access| access == "deny"), "no deny entry: {params}");
    // Codex refuses a config with profiles and no `default_permissions` when it
    // loads the thread's config again without the request's `sandbox`.
    assert_eq!(params["config"]["default_permissions"], id, "no default_permissions: {params}");
}

/// The `thread/settings/update` a mode change sent, which must select the
/// read-only profile with the mode's approval policy.
fn assert_selects_profile(outs: &[Out], id: &str) -> Value {
    let update = server_requests(outs, "thread/settings/update").pop().expect("a thread/settings/update");
    let params = &update["params"];
    assert_eq!(params["threadId"], "t");
    assert_eq!(params["permissions"], id, "{params}");
    assert_eq!(params["approvalPolicy"], "on-request");
    assert!(params.get("sandboxPolicy").is_none(), "`permissions` cannot go with `sandboxPolicy`: {params}");
    update
}

#[test]
fn a_read_only_session_starts_in_the_profile() {
    let translator = translator(CURRENT, "read-only");
    let params = new_session(&translator, json!([]));
    let id = profile_of(&params);
    assert!(id.starts_with(config::READ_ONLY_PROFILE), "{id}");
    assert_eq!(params["permissions"], id, "thread/start: {params}");
    assert!(params.get("sandbox").is_none(), "`permissions` cannot go with `sandbox`: {params}");
    assert_eq!(params["approvalPolicy"], "on-request");
    assert_defines_profile(&params, &id);
}

#[test]
fn no_config_can_add_to_the_profile() {
    // Codex merges config tables: a `[permissions.<id>]` of the user's or a
    // project's would add its grants to a profile of the same id.
    let (a, b) = (translator(CURRENT, "read-only"), translator(CURRENT, "read-only"));
    let (a, b) = (profile_of(&new_session(&a, json!([]))), profile_of(&new_session(&b, json!([]))));
    assert_ne!(a, b);
    assert_ne!(a, config::READ_ONLY_PROFILE);
}

#[test]
fn every_session_defines_the_profile_beside_its_mcp_servers() {
    let translator = translator(CURRENT, "agent");
    let params = new_session(&translator, json!([{"name": "gh", "command": "/bin/gh", "args": ["mcp"], "env": []}]));
    assert_eq!(params["sandbox"], "workspace-write");
    assert!(params.get("permissions").is_none());
    assert_defines_profile(&params, &profile_of(&params));
    assert_eq!(params["config"]["mcp_servers.gh"]["command"], "/bin/gh");
}

/// Codex merges a `-c`/config override into an entry of the same name its config layers make, key
/// by key: a person's own `[mcp_servers.cmux]` with `enabled = false` or its own `cwd` would keep
/// the session's server off or start it elsewhere. Each server the client gives is turned on and
/// runs in the session's folder, so those keys never come from the person's entry.
#[test]
fn each_given_server_is_on_and_runs_in_the_sessions_folder() {
    let translator = translator(CURRENT, "agent");
    let params = new_session(
        &translator,
        json!([
            {"name": "cmux", "command": "/A/cmux", "args": ["mcp", "serve"], "env": [{"name": "K", "value": "v"}]},
            {"name": "web", "type": "http", "url": "http://127.0.0.1:1/mcp", "headers": []},
        ]),
    );
    let cmux = &params["config"]["mcp_servers.cmux"];
    assert_eq!(cmux["command"], "/A/cmux");
    assert_eq!(cmux["args"], json!(["mcp", "serve"]));
    assert_eq!(cmux["env"], json!({"K": "v"}));
    assert_eq!(cmux["enabled"], true, "{params}");
    assert_eq!(cmux["cwd"], "/w", "{params}");
    let web = &params["config"]["mcp_servers.web"];
    assert_eq!(web["url"], "http://127.0.0.1:1/mcp");
    assert_eq!(web["enabled"], true, "{params}");
    assert!(web.get("cwd").is_none(), "an HTTP server has no working folder: {params}");
}

#[test]
fn switching_to_read_only_selects_the_profile_at_once_and_back_selects_the_sandbox() {
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let update = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
    // Until Codex took it, a turn carries it too.
    assert_eq!(turn(&translator)["permissions"], id);
    translator.from_server(&json!({"jsonrpc": "2.0", "id": update["id"], "result": {}}));
    // Codex has it: the turn sends no override.
    let params = turn(&translator);
    assert!(params.get("permissions").is_none() && params.get("sandboxPolicy").is_none(), "{params}");
    // The same mode again sends nothing.
    assert!(server_requests(&set_mode(&translator, "read-only"), "thread/settings/update").is_empty());
    let outs = set_mode(&translator, "agent");
    let params = &server_requests(&outs, "thread/settings/update")[0]["params"];
    assert!(params.get("permissions").is_none(), "{params}");
    assert_eq!(params["sandboxPolicy"]["type"], "workspaceWrite");
}

fn client_answer(outs: &[Out], id: i64) -> Option<Value> {
    outs.iter().find_map(|o| match o {
        Out::Client(m) if m["id"] == id && m.get("method").is_none() => Some(m.clone()),
        _ => None,
    })
}

fn client_updates(outs: &[Out], kind: &str) -> Vec<Value> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Client(m) if m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == kind => {
                Some(m["params"]["update"].clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_switch_on_an_older_server_without_settings_update_goes_with_the_next_turn() {
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let outs = set_mode(&translator, "read-only");
    assert!(client_answer(&outs, 2).is_none(), "answered before Codex replied: {outs:?}");
    let update = assert_selects_profile(&outs, &id);
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": update["id"],
        "error": {"code": METHOD_NOT_FOUND, "message": "method not found"}}));
    assert!(client_answer(&outs, 2).is_some_and(|a| a.get("result").is_some()), "{outs:?}");
    let params = turn(&translator);
    assert_eq!(params["permissions"], id, "turn/start: {params}");
    assert_eq!(params["approvalPolicy"], "on-request");
    assert!(params.get("sandboxPolicy").is_none(), "{params}");
}

#[test]
fn a_refused_mode_switch_answers_with_codexs_error_and_keeps_the_previous_mode() {
    let refusal = "invalid thread settings override: invalid value for `sandbox_mode`: `DangerFullAccess` is not in the allowed set [read-only, workspace-write] (set by /etc/codex/requirements.toml)";
    for (req_id, request) in [
        (
            2,
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/set_mode",
            "params": {"sessionId": "t", "modeId": "agent-full-access"}}),
        ),
        (
            2,
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/set_config_option",
            "params": {"sessionId": "t", "configId": "mode", "value": "agent-full-access"}}),
        ),
    ] {
        let translator = translator(CURRENT, "agent");
        new_session(&translator, json!([]));
        let outs = translator.from_client(&request);
        assert!(client_answer(&outs, req_id).is_none(), "answered before Codex replied: {outs:?}");
        assert!(client_updates(&outs, "current_mode_update").is_empty(), "premature mode update: {outs:?}");
        let update = server_request(outs, "thread/settings/update");
        assert_eq!(update["params"]["sandboxPolicy"]["type"], "dangerFullAccess");
        let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": update["id"],
            "error": {"code": -32600, "message": refusal}}));
        let reply = client_answer(&outs, req_id).expect("error answer for refused switch");
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert_eq!(reply["error"]["message"], refusal, "{reply}");
        assert!(client_updates(&outs, "current_mode_update").is_empty(), "emitted update on refusal: {outs:?}");
        // Session stays in its previous confirmed mode; the next turn does not resend the refused mode.
        assert_eq!(translator.state.lock().unwrap().threads["t"].mode, "agent");
        let params = turn(&translator);
        assert!(params.get("sandboxPolicy").is_none() && params.get("approvalPolicy").is_none(), "{params}");
    }
}

#[test]
fn a_refused_second_switch_restores_the_first_confirmed_mode() {
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let first = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
    let second = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 20, "method": "session/set_mode",
            "params": {"sessionId": "t", "modeId": "agent-full-access"}})),
        "thread/settings/update",
    );
    let outs = answer(&translator, &first, true);
    assert!(client_answer(&outs, 2).is_some_and(|a| a.get("result").is_some()), "{outs:?}");
    let outs = answer(&translator, &second, false);
    assert!(client_answer(&outs, 20).is_some_and(|a| a.get("error").is_some()), "{outs:?}");
    assert_eq!(translator.state.lock().unwrap().threads["t"].mode, "read-only");
    let params = turn(&translator);
    assert!(params.get("permissions").is_none() && params.get("sandboxPolicy").is_none(), "{params}");
}

#[test]
fn server_closed_answers_an_inflight_mode_switch() {
    let translator = translator(CURRENT, "agent");
    new_session(&translator, json!([]));
    let outs = set_mode(&translator, "agent-full-access");
    assert!(client_answer(&outs, 2).is_none());
    let outs = translator.server_closed("eof");
    assert!(client_answer(&outs, 2).is_some_and(|a| a.get("error").is_some()), "{outs:?}");
}

#[test]
fn a_refused_switch_after_a_failed_read_only_reconcile_keeps_read_only_unapplied() {
    let translator = translator(CURRENT, "read-only");
    let start = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": "/w", "mcpServers": []}})),
        "thread/start",
    );
    let id = profile_of(&start["params"]);
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": start["id"], "result": {
        "thread": {"id": "t", "cwd": "/w"}, "approvalPolicy": "on-request",
        "sandbox": {"type": "readOnly"}, "activePermissionProfile": {"id": ":read-only"}}}));
    let reconcile = assert_selects_profile(&outs, &id);
    answer(&translator, &reconcile, false);
    // A subsequent refused client switch restores read-only without marking it applied.
    let switch = server_request(set_mode(&translator, "agent-full-access"), "thread/settings/update");
    let outs = answer(&translator, &switch, false);
    assert!(client_answer(&outs, 2).is_some_and(|a| a.get("error").is_some()), "{outs:?}");
    let params = turn(&translator);
    assert_eq!(params["permissions"], id, "read-only profile override dropped after rollback: {params}");
}

#[test]
fn a_newly_discovered_subagent_still_sends_its_mode_override_on_first_turn() {
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let _switch = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
    // Child thread appears while parent's switch is still pending.
    translator.from_server(&json!({"jsonrpc": "2.0", "method": "thread/started",
        "params": {"thread": {"id": "child", "parentThreadId": "t"}}}));
    let child_turn = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 30, "method": "session/prompt",
            "params": {"sessionId": "child", "prompt": [{"type": "text", "text": "go"}]}})),
        "turn/start",
    )["params"]
        .clone();
    assert_eq!(child_turn["permissions"], id, "subagent omitted read-only override: {child_turn}");
}

#[test]
fn a_delayed_older_mode_success_never_overwrites_a_newer_confirmation() {
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let first = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
    let second = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 20, "method": "session/set_mode",
            "params": {"sessionId": "t", "modeId": "ask"}})),
        "thread/settings/update",
    );
    // Newer switch succeeds first.
    let outs = answer(&translator, &second, true);
    assert!(client_answer(&outs, 20).is_some_and(|a| a.get("result").is_some()), "{outs:?}");
    assert_eq!(client_updates(&outs, "current_mode_update")[0]["currentModeId"], "ask");
    // Older switch answers later: answered ok, but does not overwrite confirmed_mode or emit read-only.
    let outs = answer(&translator, &first, true);
    assert!(client_answer(&outs, 2).is_some_and(|a| a.get("result").is_some()), "{outs:?}");
    assert!(client_updates(&outs, "current_mode_update").is_empty(), "stale update emitted: {outs:?}");
    // A subsequent refused switch rolls back to `ask`, not the superseded `read-only`.
    let third = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 21, "method": "session/set_mode",
            "params": {"sessionId": "t", "modeId": "agent-full-access"}})),
        "thread/settings/update",
    );
    answer(&translator, &third, false);
    assert_eq!(translator.state.lock().unwrap().threads["t"].mode, "ask");
}

#[test]
fn an_older_unsupported_method_reply_reports_consistent_mode_and_options() {
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let first = assert_selects_profile(
        &translator.from_client(&json!({"jsonrpc": "2.0", "id": 2, "method": "session/set_config_option",
            "params": {"sessionId": "t", "configId": "mode", "value": "read-only"}})),
        &id,
    );
    let _second = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 20, "method": "session/set_config_option",
            "params": {"sessionId": "t", "configId": "mode", "value": "agent-full-access"}})),
        "thread/settings/update",
    );
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": first["id"],
        "error": {"code": METHOD_NOT_FOUND, "message": "method not found"}}));
    let reply = client_answer(&outs, 2).expect("reply for first config switch");
    let opt_mode = reply["result"]["configOptions"]
        .as_array()
        .and_then(|arr| arr.iter().find(|o| o["id"] == "mode"))
        .and_then(|o| o["currentValue"].as_str());
    assert_eq!(opt_mode, Some("read-only"), "{reply}");
    assert_eq!(client_updates(&outs, "current_mode_update")[0]["currentModeId"], "read-only");
    // Pending second selection is preserved.
    assert_eq!(translator.state.lock().unwrap().threads["t"].mode, "agent-full-access");
}

/// The work a command prompt sent the app-server (`review/start`,
/// `thread/goal/set`), if any.
fn work(outs: &[Out]) -> Option<Value> {
    outs.iter().find_map(|o| match o {
        Out::Server(m) if m["method"] == "review/start" || m["method"] == "thread/goal/set" => Some(m.clone()),
        _ => None,
    })
}

fn answer(translator: &Translator, request: &Value, ok: bool) -> Vec<Out> {
    let reply = if ok {
        json!({"jsonrpc": "2.0", "id": request["id"], "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32600, "message": "profile refused"}})
    };
    translator.from_server(&reply)
}

/// The prompt's answer among `outs` (request id 3).
fn prompt_answer(outs: &[Out]) -> Option<Value> {
    outs.iter().find_map(|o| match o {
        Out::Client(m) if m["id"] == 3 && m.get("method").is_none() => Some(m.clone()),
        _ => None,
    })
}

#[test]
fn a_review_or_goal_starts_only_once_codex_took_the_mode() {
    for command in ["/review", "/goal tidy up"] {
        let translator = translator(CURRENT, "agent");
        let id = profile_of(&new_session(&translator, json!([])));
        // The switch is still on its way: the work waits for it.
        let update = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
        let outs = translator.from_client(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": "t", "prompt": [{"type": "text", "text": command}]}}));
        assert!(work(&outs).is_none(), "{command} started before Codex took the mode: {outs:?}");
        let outs = answer(&translator, &update, true);
        assert!(work(&outs).is_some(), "{command} did not start once Codex took the mode: {outs:?}");
    }
}

#[test]
fn a_review_or_goal_never_starts_in_the_old_mode() {
    for command in ["/review", "/goal tidy up"] {
        // Work queued behind an in-flight mode switch fails if Codex refuses the switch.
        let translator = translator(CURRENT, "agent");
        let id = profile_of(&new_session(&translator, json!([])));
        let update = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
        let outs = translator.from_client(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": "t", "prompt": [{"type": "text", "text": command}]}}));
        assert!(work(&outs).is_none(), "{command} started before Codex took the mode: {outs:?}");
        let outs = answer(&translator, &update, false);
        assert!(work(&outs).is_none(), "{command} started in the old mode: {outs:?}");
        assert!(client_answer(&outs, 2).is_some_and(|a| a.get("error").is_some()), "{command}: {outs:?}");
        let answer_ =
            prompt_answer(&outs).unwrap_or_else(|| panic!("{command}: the prompt was not answered: {outs:?}"));
        assert!(answer_.get("error").is_some(), "{command}: {answer_}");
        let t = translator.state.lock().unwrap();
        let t = &t.threads["t"];
        assert!(t.prompt.is_none() && !t.starting, "{command}: {t:?}");
    }
    for command in ["/review", "/goal tidy up"] {
        // When an internal read-only reconcile fails, the session keeps read-only and
        // retries the profile before starting work, failing if refused again.
        let translator = translator(CURRENT, "read-only");
        let start = server_request(
            translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
                "params": {"cwd": "/w", "mcpServers": []}})),
            "thread/start",
        );
        let id = profile_of(&start["params"]);
        let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": start["id"], "result": {
            "thread": {"id": "t", "cwd": "/w"}, "approvalPolicy": "on-request",
            "sandbox": {"type": "readOnly"}, "activePermissionProfile": {"id": ":read-only"}}}));
        let update = assert_selects_profile(&outs, &id);
        answer(&translator, &update, false);
        let outs = translator.from_client(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": "t", "prompt": [{"type": "text", "text": command}]}}));
        assert!(work(&outs).is_none(), "{command} started before Codex took the mode: {outs:?}");
        let retry = assert_selects_profile(&outs, &id);
        let outs = answer(&translator, &retry, false);
        assert!(work(&outs).is_none(), "{command} started in the old mode: {outs:?}");
        let answer_ =
            prompt_answer(&outs).unwrap_or_else(|| panic!("{command}: the prompt was not answered: {outs:?}"));
        assert!(answer_.get("error").is_some(), "{command}: {answer_}");
        let t = translator.state.lock().unwrap();
        let t = &t.threads["t"];
        assert!(t.prompt.is_none() && !t.starting, "{command}: {t:?}");
    }
}

#[test]
fn a_cancel_drops_work_that_waits_for_the_mode() {
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let update = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
    translator.from_client(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": "t", "prompt": [{"type": "text", "text": "/review"}]}}));
    let outs =
        translator.from_client(&json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "t"}}));
    let answer_ = prompt_answer(&outs).expect("the prompt's answer");
    assert_eq!(answer_["result"]["stopReason"], "cancelled");
    assert!(work(&answer(&translator, &update, true)).is_none(), "a cancelled review started");
}

#[test]
fn work_waits_for_the_last_mode_picked_not_an_older_one() {
    // Read-only, then back to agent, both on their way; a review waits.
    let translator = translator(CURRENT, "agent");
    let id = profile_of(&new_session(&translator, json!([])));
    let older = assert_selects_profile(&set_mode(&translator, "read-only"), &id);
    let newer = server_request(set_mode(&translator, "agent"), "thread/settings/update");
    let outs = translator.from_client(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": "t", "prompt": [{"type": "text", "text": "/review"}]}}));
    assert!(work(&outs).is_none(), "the review started before Codex took the mode: {outs:?}");
    // The older pick is refused: the review still waits for the newer one.
    let outs = answer(&translator, &older, false);
    assert!(prompt_answer(&outs).is_none() && work(&outs).is_none(), "{outs:?}");
    let outs = answer(&translator, &newer, true);
    assert!(work(&outs).is_some(), "the review did not start once Codex took the mode: {outs:?}");
}

/// A `session/resume` of `t` sent now, answered by `answer_resume` with
/// Codex's view of the thread.
fn resume_request(translator: &Translator) -> Value {
    server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 4, "method": "session/resume",
            "params": {"sessionId": "t", "cwd": "/w", "mcpServers": []}})),
        "thread/resume",
    )
}

fn answer_resume(translator: &Translator, request: &Value, view: Value) -> Vec<Out> {
    let mut r = json!({"thread": {"id": "t", "cwd": "/w"}});
    r.as_object_mut().unwrap().extend(view.as_object().unwrap().clone());
    translator.from_server(&json!({"jsonrpc": "2.0", "id": request["id"], "result": r}))
}

#[test]
fn a_mode_picked_while_a_resume_is_on_its_way_stays_the_sessions_mode() {
    // Read-only, resumed; full access picked before the resume answers.
    let translator = translator(CURRENT, "read-only");
    let id = profile_of(&new_session(&translator, json!([])));
    let resume = resume_request(&translator);
    let update = server_request(set_mode(&translator, "agent-full-access"), "thread/settings/update");
    let outs = answer_resume(
        &translator,
        &resume,
        json!({"approvalPolicy": "on-request",
        "sandbox": {"type": "readOnly"}, "activePermissionProfile": {"id": id, "extends": ":read-only"}}),
    );
    assert!(server_requests(&outs, "thread/settings/update").is_empty(), "a second update: {outs:?}");
    answer(&translator, &update, true);
    assert_eq!(translator.state.lock().unwrap().threads["t"].mode, "agent-full-access");

    // Full access, resumed; read-only picked before the resume answers with
    // the thread as it was: the session is read-only, and Codex has it once
    // the update is through.
    let translator = self::translator(CURRENT, "agent-full-access");
    new_session(&translator, json!([]));
    let resume = resume_request(&translator);
    let update = assert_selects_profile(&set_mode(&translator, "read-only"), &id_of(&translator));
    let outs = answer_resume(
        &translator,
        &resume,
        json!({"approvalPolicy": "never",
        "sandbox": {"type": "dangerFullAccess"}}),
    );
    assert!(server_requests(&outs, "thread/settings/update").is_empty(), "a second update: {outs:?}");
    answer(&translator, &update, true);
    assert_eq!(translator.state.lock().unwrap().threads["t"].mode, "read-only");
    let params = turn(&translator);
    assert!(params.get("permissions").is_none() && params.get("sandboxPolicy").is_none(), "{params}");
}

/// The read-only profile id `translator` defines.
fn id_of(translator: &Translator) -> String {
    translator.state.lock().unwrap().read_only_profile.clone()
}

#[test]
fn a_resumed_or_forked_read_only_session_stays_in_the_profile() {
    let translator = translator(CURRENT, "read-only");
    let id = profile_of(&new_session(&translator, json!([])));
    for method in ["session/resume", "session/load", "session/fork"] {
        let params = server_request(
            translator.from_client(&json!({"jsonrpc": "2.0", "id": 4, "method": method,
                "params": {"sessionId": "t", "cwd": "/w", "mcpServers": []}})),
            if method == "session/fork" { "thread/fork" } else { "thread/resume" },
        )["params"]
            .clone();
        assert_eq!(params["permissions"], id, "{method}: {params}");
        assert!(params.get("sandbox").is_none(), "{method}: {params}");
        assert_defines_profile(&params, &id);
    }
}

#[test]
fn a_resume_codex_did_not_apply_is_applied_after_it() {
    let translator = translator(CURRENT, "read-only");
    let id = profile_of(&new_session(&translator, json!([])));
    let resume = |result: Value| {
        let request = server_request(
            translator.from_client(&json!({"jsonrpc": "2.0", "id": 4, "method": "session/resume",
                "params": {"sessionId": "t", "cwd": "/w", "mcpServers": []}})),
            "thread/resume",
        );
        let mut r = json!({"thread": {"id": "t", "cwd": "/w"}});
        r.as_object_mut().unwrap().extend(result.as_object().unwrap().clone());
        translator.from_server(&json!({"jsonrpc": "2.0", "id": request["id"], "result": r}))
    };
    // Still loaded in Codex in another mode: it kept that one.
    let outs = resume(json!({"approvalPolicy": "on-request", "sandbox": {"type": "workspaceWrite"}}));
    assert_selects_profile(&outs, &id);
    // Resumed in the profile: nothing more to send.
    let outs = resume(json!({"approvalPolicy": "on-request", "sandbox": {"type": "readOnly"},
        "activePermissionProfile": {"id": id, "extends": ":read-only"}}));
    assert!(server_requests(&outs, "thread/settings/update").is_empty(), "{outs:?}");
}

#[test]
fn a_resume_never_widens_what_codex_runs() {
    // An agent session whose thread Codex still runs read-only stays so.
    let translator = translator(CURRENT, "agent");
    new_session(&translator, json!([]));
    let request = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 4, "method": "session/resume",
            "params": {"sessionId": "t", "cwd": "/w", "mcpServers": []}})),
        "thread/resume",
    );
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": request["id"], "result": {
        "thread": {"id": "t", "cwd": "/w"}, "approvalPolicy": "untrusted", "sandbox": {"type": "readOnly"}}}));
    assert!(server_requests(&outs, "thread/settings/update").is_empty(), "{outs:?}");
}

#[test]
fn a_start_or_fork_codex_did_not_put_in_the_profile_is_moved_into_it() {
    // Managed requirements can make Codex start a thread in another profile
    // than the one asked for, with no error.
    let translator = translator(CURRENT, "read-only");
    let start = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": "/w", "mcpServers": []}})),
        "thread/start",
    );
    let id = profile_of(&start["params"]);
    let elsewhere = json!({"approvalPolicy": "on-request", "sandbox": {"type": "readOnly"},
        "activePermissionProfile": {"id": ":read-only"}});
    let mut r = json!({"thread": {"id": "t", "cwd": "/w"}});
    r.as_object_mut().unwrap().extend(elsewhere.as_object().unwrap().clone());
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": start["id"], "result": r}));
    let update = assert_selects_profile(&outs, &id);
    answer(&translator, &update, true);

    let fork = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 4, "method": "session/fork",
            "params": {"sessionId": "t", "cwd": "/w", "mcpServers": []}})),
        "thread/fork",
    );
    let mut r = json!({"thread": {"id": "f", "cwd": "/w"}});
    r.as_object_mut().unwrap().extend(elsewhere.as_object().unwrap().clone());
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": fork["id"], "result": r}));
    let update = server_request(outs, "thread/settings/update");
    assert_eq!(update["params"]["threadId"], "f", "{update}");
    assert_eq!(update["params"]["permissions"], id, "{update}");
}

#[test]
fn a_title_thread_codex_did_not_put_in_the_profile_never_runs() {
    for (active, runs) in [(None, false), (Some(":read-only"), false), (Some("the profile"), true)] {
        let translator = translator(CURRENT, "agent");
        let id = profile_of(&new_session(&translator, json!([])));
        let mut outs = Vec::new();
        translator.state.lock().unwrap().generate_title("t", Some("fix the build".into()), &mut outs);
        let start = server_request(outs, "thread/start");
        let mut r = json!({"thread": {"id": "title", "cwd": "/w"}, "approvalPolicy": "never",
            "sandbox": {"type": "readOnly"}});
        if let Some(active) = active {
            r["activePermissionProfile"] = json!({"id": if runs { id.as_str() } else { active }});
        }
        let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": start["id"], "result": r}));
        assert_eq!(!server_requests(&outs, "turn/start").is_empty(), runs, "{active:?}: {outs:?}");
    }
}

#[test]
fn the_title_thread_runs_read_only_and_asks_nothing() {
    let translator = translator(CURRENT, "agent-full-access");
    let id = profile_of(&new_session(&translator, json!([])));
    let mut outs = Vec::new();
    translator.state.lock().unwrap().generate_title("t", Some("fix the build".into()), &mut outs);
    let params = server_request(outs, "thread/start")["params"].clone();
    assert_eq!(params["ephemeral"], true);
    assert_eq!(params["approvalPolicy"], "never", "{params}");
    assert_eq!(params["permissions"], id, "{params}");
    assert_defines_profile(&params, &id);
}

#[test]
fn an_app_server_without_the_profile_check_keeps_the_sandbox_mode() {
    // Before 0.136.0 a deny entry did not keep a rules-allowed command in the
    // sandbox, and `extends` arrived in 0.133.0: such a server gets today's form.
    let translator = translator("codex_cli_rs/0.135.0 (Linux; x86_64)", "read-only");
    let params = new_session(&translator, json!([]));
    assert_eq!(params["sandbox"], "read-only", "{params}");
    assert!(params.get("permissions").is_none() && params.get("config").is_none(), "{params}");
    set_mode(&translator, "agent");
    let outs = set_mode(&translator, "read-only");
    let params = &server_requests(&outs, "thread/settings/update")[0]["params"];
    assert_eq!(params["sandboxPolicy"]["type"], "readOnly", "{params}");
    assert!(params.get("permissions").is_none());
}

/// `_meta.cmux.mcpServerEnv` on a session request reaches `thread/start` as env overrides for the
/// person's own server of that name (the client sends it where it gives no `cmux` of its own, so
/// the person's entry knows which chat starts it).
#[test]
fn a_persons_own_server_gets_the_env_keys_the_client_names() {
    let translator = translator(CURRENT, "agent");
    let start = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": "/w", "mcpServers": [],
                "_meta": {"cmux": {"mcpServerEnv": {"cmux": {"CMUX_AGENT_SESSION": "s-1", "CMUX_AGENT_TOOLS_ANSWER": "off"}}}}}})),
        "thread/start",
    );
    let config = &start["params"]["config"];
    assert_eq!(config["mcp_servers.cmux.env.CMUX_AGENT_SESSION"], "s-1", "{start}");
    assert_eq!(config["mcp_servers.cmux.env.CMUX_AGENT_TOOLS_ANSWER"], "off", "{start}");
    assert!(config.get("mcp_servers.cmux").is_none(), "no definition of its own: {start}");
}

/// The same keys go with a resumed and a forked thread, which start the person's entry again.
#[test]
fn a_resumed_or_forked_thread_gets_the_env_keys_too() {
    let translator = translator(CURRENT, "agent");
    let meta = json!({"cmux": {"mcpServerEnv": {"cmux": {"CMUX_AGENT_SESSION": "s-1"}}}});
    for (method, expect) in
        [("session/load", "thread/resume"), ("session/resume", "thread/resume"), ("session/fork", "thread/fork")]
    {
        let request = server_request(
            translator.from_client(&json!({"jsonrpc": "2.0", "id": 2, "method": method,
                "params": {"sessionId": "t", "cwd": "/w", "mcpServers": [], "_meta": meta}})),
            expect,
        );
        assert_eq!(
            request["params"]["config"]["mcp_servers.cmux.env.CMUX_AGENT_SESSION"], "s-1",
            "{method}: {request}"
        );
    }
}

/// `_meta.cmux.mcpServerEntry` reaches `thread/start` as the person's own entry, whole: its
/// command and args with the env keys, never env keys alone.
#[test]
fn a_persons_own_entry_reaches_the_thread_whole() {
    let translator = translator(CURRENT, "agent");
    let start = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": "/w", "mcpServers": [],
                "_meta": {"cmux": {"mcpServerEntry": {"cmux": {"command": "/opt/cmux", "args": ["mcp", "serve"],
                    "env": {"CMUX_AGENT_SESSION": "s-1"}}}}}}})),
        "thread/start",
    );
    let config = &start["params"]["config"];
    assert_eq!(config["mcp_servers.cmux.command"], "/opt/cmux", "{start}");
    assert_eq!(config["mcp_servers.cmux.args"], json!(["mcp", "serve"]), "{start}");
    assert_eq!(config["mcp_servers.cmux.env.CMUX_AGENT_SESSION"], "s-1", "{start}");
}

/// The same entry goes with a resumed and a forked thread, which start the person's server again.
#[test]
fn a_resumed_or_forked_thread_gets_the_persons_entry_too() {
    let translator = translator(CURRENT, "agent");
    let meta = json!({"cmux": {"mcpServerEntry": {"cmux": {"command": "/opt/cmux", "args": ["mcp", "serve"]}}}});
    for (method, expect) in
        [("session/load", "thread/resume"), ("session/resume", "thread/resume"), ("session/fork", "thread/fork")]
    {
        let request = server_request(
            translator.from_client(&json!({"jsonrpc": "2.0", "id": 2, "method": method,
                "params": {"sessionId": "t", "cwd": "/w", "mcpServers": [], "_meta": meta}})),
            expect,
        );
        assert_eq!(request["params"]["config"]["mcp_servers.cmux.command"], "/opt/cmux", "{method}: {request}");
    }
}

/// A translator under an outer sandbox (`Options::outer_sandbox`), past
/// `initialize` and `model/list`, new sessions starting in `mode`.
fn outer(mode: &str) -> Translator {
    let translator = Translator::new(Options { default_mode: mode.into(), outer_sandbox: true, ..Options::default() });
    let init = server_request(translator.start(), "initialize")["id"].clone();
    let list = server_request(
        translator.from_server(&json!({"jsonrpc": "2.0", "id": init, "result": {"userAgent": CURRENT}})),
        "model/list",
    )["id"]
        .clone();
    translator.from_server(&json!({"jsonrpc": "2.0", "id": list, "result": {"data": []}}));
    translator
}

const OUTER_APPROVAL: [(&str, &str); 4] =
    [("ask", "untrusted"), ("read-only", "untrusted"), ("agent", "on-request"), ("agent-full-access", "never")];

#[test]
fn under_an_outer_sandbox_every_mode_starts_with_codexs_sandbox_off() {
    for (mode, approval) in OUTER_APPROVAL {
        let translator = outer(mode);
        let start = server_request(
            translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
                "params": {"cwd": "/w", "mcpServers": []}})),
            "thread/start",
        );
        let params = &start["params"];
        assert_eq!(params["sandbox"], "danger-full-access", "{mode}: {params}");
        assert!(params.get("permissions").is_none(), "{mode}: {params}");
        assert_eq!(params["approvalPolicy"], approval, "{mode}: {params}");
    }
}

#[test]
fn under_an_outer_sandbox_a_mode_change_sends_its_approval_with_the_sandbox_off() {
    for (mode, approval) in OUTER_APPROVAL {
        let start_in = if mode == "agent" { "ask" } else { "agent" };
        let translator = outer(start_in);
        new_session(&translator, json!([]));
        let update = server_request(set_mode(&translator, mode), "thread/settings/update");
        let params = &update["params"];
        assert_eq!(params["approvalPolicy"], approval, "{mode}: {params}");
        assert_eq!(params["sandboxPolicy"]["type"], "dangerFullAccess", "{mode}: {params}");
        assert!(params.get("permissions").is_none(), "{mode}: {params}");
    }
}

#[test]
fn under_an_outer_sandbox_a_read_only_thread_in_its_approval_is_not_sent_again() {
    let translator = outer("read-only");
    let start = server_request(
        translator.from_client(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": "/w", "mcpServers": []}})),
        "thread/start",
    );
    // Codex starts it as asked: nothing more to send.
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": start["id"], "result": {
        "thread": {"id": "t", "cwd": "/w"}, "approvalPolicy": "untrusted", "sandbox": {"type": "dangerFullAccess"}}}));
    assert!(server_requests(&outs, "thread/settings/update").is_empty(), "{outs:?}");
    let resume = |view: Value| {
        let request = resume_request(&translator);
        answer_resume(&translator, &request, view)
    };
    // Codex has it in Read Only's approval with its sandbox off: settled.
    let outs = resume(json!({"approvalPolicy": "untrusted", "sandbox": {"type": "dangerFullAccess"}}));
    assert!(server_requests(&outs, "thread/settings/update").is_empty(), "{outs:?}");
    // Codex kept a wider approval: moved into Read Only once.
    let outs = resume(json!({"approvalPolicy": "on-request", "sandbox": {"type": "dangerFullAccess"}}));
    let update = server_request(outs, "thread/settings/update");
    assert_eq!(update["params"]["approvalPolicy"], "untrusted", "{update}");
    assert_eq!(update["params"]["sandboxPolicy"]["type"], "dangerFullAccess", "{update}");
}

#[test]
fn under_an_outer_sandbox_titles_still_run_read_only_and_ask_nothing() {
    let translator = outer("read-only");
    new_session(&translator, json!([]));
    let id = id_of(&translator);
    let mut outs = Vec::new();
    translator.state.lock().unwrap().generate_title("t", Some("fix the build".into()), &mut outs);
    let start = server_request(outs, "thread/start");
    assert_eq!(start["params"]["approvalPolicy"], "never", "{start}");
    assert_eq!(start["params"]["permissions"], id, "{start}");
    let r = json!({"thread": {"id": "title", "cwd": "/w"}, "approvalPolicy": "never",
        "sandbox": {"type": "readOnly"}, "activePermissionProfile": {"id": id}});
    let outs = translator.from_server(&json!({"jsonrpc": "2.0", "id": start["id"], "result": r}));
    assert!(!server_requests(&outs, "turn/start").is_empty(), "no title turn: {outs:?}");
}

#[test]
fn without_an_outer_sandbox_the_modes_are_unchanged() {
    let translator = translator(CURRENT, "agent");
    let params = new_session(&translator, json!([]));
    assert_eq!(params["sandbox"], "workspace-write", "{params}");
    assert_eq!(params["approvalPolicy"], "on-request", "{params}");
    let outs = set_mode(&translator, "ask");
    let params = &server_requests(&outs, "thread/settings/update")[0]["params"];
    assert_eq!(params["approvalPolicy"], "untrusted", "{params}");
    assert_eq!(params["sandboxPolicy"]["type"], "workspaceWrite", "{params}");
}
