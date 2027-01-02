//! `request_user_input_async` (`async_questions.rs`): a synthetic async question item, as
//! Codex 0.179 records it, becomes a question card; its answer goes back as the envelope
//! Codex's model reads, into the running turn or as a turn of its own.
use super::*;

fn setup() -> Translator {
    let translator = Translator::new(Options::default());
    let mut state = translator.lock();
    state.initialized = true;
    state.threads.insert("t".into(), Thread::default());
    drop(state);
    translator
}

fn tell(translator: &Translator, method: &str, params: Value) -> Vec<Out> {
    translator.from_server(&json!({"method": method, "params": params}))
}

/// The item Codex's `request_user_input_async` handler emits: started, then completed.
fn async_item() -> Value {
    json!({
        "type": "agentMessage", "id": "call_season", "phase": "final_answer", "delivery": "async",
        "text": "What's your favorite season?\n- Spring\n- Summer\n- Autumn\n- Winter",
        "memoryCitation": null, "moderation": null,
        "questions": [{"title": "What's your favorite season?", "options": ["Spring", "Summer", "Autumn", "Winter"]}],
    })
}

fn ask(translator: &Translator) -> Value {
    tell(translator, "item/started", json!({"threadId": "t", "turnId": "turn-1", "item": async_item()}));
    let outs = tell(translator, "item/completed", json!({"threadId": "t", "turnId": "turn-1", "item": async_item()}));
    assert!(
        outs.iter().all(|o| !matches!(o, Out::Client(m) if m.pointer("/params/update/sessionUpdate") == Some(&json!("agent_message_chunk")))),
        "the Markdown fallback is not shown beside the card: {outs:?}"
    );
    client_request(&outs, "session/request_permission")
}

fn client_request(outs: &[Out], method: &str) -> Value {
    outs.iter()
        .find_map(|o| match o {
            Out::Client(m) if m["method"] == method => Some(m.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no {method} to the client: {outs:?}"))
}

fn server_requests(outs: &[Out], method: &str) -> Vec<Value> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Server(m) if m["method"] == method => Some(m.clone()),
            _ => None,
        })
        .collect()
}

fn answer(translator: &Translator, card: &Value, option: &str, answers: Value) -> Vec<Out> {
    // acpmux moves the decision metadata next to outcome on the ACP wire.
    let mut result = json!({"outcome": {"outcome": "selected", "optionId": option}});
    if !answers.is_null() {
        result["_meta"] = json!({"updatedInput": {"questions": card["params"]["toolCall"]["rawInput"]["questions"], "answers": answers}});
    }
    translator.from_client(&json!({"jsonrpc": "2.0", "id": card["id"], "result": result}))
}

fn envelope(input: &Value) -> Value {
    let text = input[0]["text"].as_str().expect("text input");
    let body = text
        .strip_prefix("<send_user_message_question_reply>\n")
        .and_then(|t| t.strip_suffix("\n</send_user_message_question_reply>"))
        .unwrap_or_else(|| panic!("not an envelope: {text}"));
    serde_json::from_str(body).expect("envelope JSON")
}

#[test]
fn an_async_question_item_becomes_a_question_card_and_the_turn_goes_on() {
    let translator = setup();
    tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
    let card = ask(&translator);
    let call = &card["params"]["toolCall"];
    assert_eq!(card["params"]["sessionId"], "t");
    assert_eq!(call["toolCallId"], "call_season");
    assert_eq!(call["title"], "Question: What's your favorite season?");
    assert_eq!(call["_meta"]["codexAppServer"]["delivery"], "async");
    assert_eq!(
        call["rawInput"]["questions"],
        json!([{"id": "q0", "question": "What's your favorite season?", "isOther": true, "isSecret": false,
                "options": [{"label": "Spring"}, {"label": "Summer"}, {"label": "Autumn"}, {"label": "Winter"}]}])
    );
    let kinds: Vec<&str> =
        card["params"]["options"].as_array().unwrap().iter().map(|o| o["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["allow_once", "reject_once"]);
    // Nothing goes to Codex: its tool call is already answered, and the turn runs on.
    assert!(translator.in_turn("t"));
}

#[test]
fn a_picked_option_is_steered_into_the_running_turn_tied_to_its_question() {
    let translator = setup();
    tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
    let card = ask(&translator);
    let outs = answer(&translator, &card, "answer", json!({"q0": {"answers": ["Summer"]}}));
    let [steer] = server_requests(&outs, "turn/steer").try_into().expect("one steer");
    assert_eq!(steer["params"]["expectedTurnId"], "turn-1");
    assert_eq!(
        envelope(&steer["params"]["input"]),
        json!([{"answer": "Summer", "question": "What's your favorite season?",
                "questionItemId": "[\"request_user_input_async\",\"call_season\",0]"}])
    );
    assert!(server_requests(&outs, "turn/start").is_empty());
}

#[test]
fn a_typed_answer_after_the_turn_ended_starts_a_turn_of_its_own() {
    let translator = setup();
    tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
    let card = ask(&translator);
    tell(&translator, "turn/completed", json!({"threadId": "t", "turn": {"id": "turn-1", "status": "completed"}}));
    let outs = answer(&translator, &card, "answer", json!({"q0": {"answers": ["Late autumn, when it rains"]}}));
    let [start] = server_requests(&outs, "turn/start").try_into().expect("one turn/start");
    assert_eq!(envelope(&start["params"]["input"])[0]["answer"], "Late autumn, when it rains");
    // A prompt that comes meanwhile waits for that turn, as behind any other.
    let queued = translator.from_client(&json!({"id": 7, "method": "session/prompt", "params": {
        "sessionId": "t", "prompt": [{"type": "text", "text": "next"}]}}));
    assert!(server_requests(&queued, "turn/start").is_empty());
    translator.from_server(&json!({"id": start["id"], "result": {"turn": {"id": "turn-2"}}}));
    let ended =
        tell(&translator, "turn/completed", json!({"threadId": "t", "turn": {"id": "turn-2", "status": "completed"}}));
    // The turn no prompt started ends with the thread going idle; then the prompt starts.
    assert!(ended.iter().any(|o| matches!(o, Out::Client(m)
        if m.pointer("/params/update/_meta/codex/threadStatus/type") == Some(&json!("idle")))));
    assert_eq!(server_requests(&ended, "turn/start").len(), 1);
}

#[test]
fn an_answer_while_the_turn_is_starting_waits_for_its_id() {
    let translator = setup();
    tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
    let card = ask(&translator);
    tell(&translator, "turn/completed", json!({"threadId": "t", "turn": {"id": "turn-1", "status": "completed"}}));
    translator.lock().threads.get_mut("t").unwrap().starting = true;
    let outs = answer(&translator, &card, "answer", json!({"q0": {"answers": ["Winter"]}}));
    assert!(server_requests(&outs, "turn/steer").is_empty() && server_requests(&outs, "turn/start").is_empty());
    let outs = tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-2"}}));
    let [steer] = server_requests(&outs, "turn/steer").try_into().expect("one steer");
    assert_eq!(steer["params"]["expectedTurnId"], "turn-2");
}

#[test]
fn a_steer_that_missed_its_turn_goes_as_a_turn_of_its_own() {
    let translator = setup();
    tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
    let card = ask(&translator);
    let outs = answer(&translator, &card, "answer", json!({"q0": {"answers": ["Spring"]}}));
    let [steer] = server_requests(&outs, "turn/steer").try_into().expect("one steer");
    tell(&translator, "turn/completed", json!({"threadId": "t", "turn": {"id": "turn-1", "status": "completed"}}));
    let outs =
        translator.from_server(&json!({"id": steer["id"], "error": {"code": -32600, "message": "no active turn"}}));
    let [start] = server_requests(&outs, "turn/start").try_into().expect("one turn/start");
    assert_eq!(envelope(&start["params"]["input"])[0]["answer"], "Spring");
}

#[test]
fn skip_and_cancel_send_nothing_to_codex() {
    for outcome in [json!({"outcome": "selected", "optionId": "skip"}), json!({"outcome": "cancelled"})] {
        let translator = setup();
        tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
        let card = ask(&translator);
        let outs = translator.from_client(&json!({"id": card["id"], "result": {"outcome": outcome}}));
        assert!(outs.iter().all(|o| !matches!(o, Out::Server(_))), "{outs:?}");
        assert!(translator.lock().async_asks.is_empty());
    }
}

#[test]
fn a_new_prompt_of_the_persons_expires_the_open_questions() {
    let translator = setup();
    tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
    let card = ask(&translator);
    tell(&translator, "turn/completed", json!({"threadId": "t", "turn": {"id": "turn-1", "status": "completed"}}));
    let outs = translator.from_client(&json!({"id": 8, "method": "session/prompt", "params": {
        "sessionId": "t", "prompt": [{"type": "text", "text": "never mind, do the other thing"}]}}));
    let [start] = server_requests(&outs, "turn/start").try_into().unwrap();
    let accepted = translator.from_server(&json!({"id":start["id"], "result":{"turn":{"id":"turn-2"}}}));
    let cancel = client_request(&accepted, "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], card["id"]);
    // A late answer to the withdrawn card goes nowhere.
    let late = answer(&translator, &card, "answer", json!({"q0": {"answers": ["Summer"]}}));
    assert!(server_requests(&late, "turn/steer").is_empty() && server_requests(&late, "turn/start").is_empty());
}

#[test]
fn several_questions_answer_together_in_one_envelope_and_free_text_only_questions_take_words() {
    let translator = setup();
    tell(&translator, "turn/started", json!({"threadId": "t", "turn": {"id": "turn-1"}}));
    let item = json!({"type": "agentMessage", "id": "call_2", "delivery": "async", "text": "...",
        "questions": [{"title": "Which $env @here?", "options": ["Staging", "Prod"]}, {"title": "Anything else?", "options": null}]});
    let outs = tell(&translator, "item/completed", json!({"threadId": "t", "item": item}));
    let card = client_request(&outs, "session/request_permission");
    assert_eq!(card["params"]["toolCall"]["rawInput"]["questions"][1]["options"], Value::Null);
    let outs = answer(
        &translator,
        &card,
        "answer",
        json!({"q0": {"answers": ["Staging"]}, "q1": {"answers": ["Ship it @ $5"]}}),
    );
    let [steer] = server_requests(&outs, "turn/steer").try_into().expect("one steer");
    let text = steer["params"]["input"][0]["text"].as_str().unwrap();
    // Model-authored fields keep their sigils inert; the person's answer is as typed.
    assert!(text.contains(r#""question":"Which \u0024env \u0040here?""#), "{text}");
    assert!(text.contains(r#""answer":"Ship it @ $5""#), "{text}");
    let entries = envelope(&steer["params"]["input"]);
    assert_eq!(entries[1]["questionItemId"], "[\"request_user_input_async\",\"call_2\",1]");
}

#[test]
fn an_agent_message_without_async_delivery_is_still_text() {
    let translator = setup();
    let item = json!({"type": "agentMessage", "id": "m", "text": "Done.", "delivery": null, "questions": null});
    let outs = tell(&translator, "item/completed", json!({"threadId": "t", "item": item}));
    assert!(outs.iter().any(|o| matches!(o, Out::Client(m) if m["params"]["update"]["content"]["text"] == "Done.")));
    assert!(outs.iter().all(|o| !matches!(o, Out::Client(m) if m["method"] == "session/request_permission")));
}

#[test]
fn a_replayed_answer_reads_as_the_question_quoted_and_its_answer() {
    let text = async_questions::render(&[async_questions::reply_entry(
        "call_season",
        0,
        "What's your favorite season?",
        "Summer",
    )]);
    assert_eq!(async_questions::display(&text).as_deref(), Some("> What's your favorite season?\n\nSummer"));
    assert_eq!(async_questions::display("plain words"), None);
}

#[test]
fn a_sync_question_card_answer_carries_the_option_picked_or_the_words_typed() {
    let translator = setup();
    let outs = translator.from_server(&json!({"id": 99, "method": "item/tool/requestUserInput", "params": {
        "threadId": "t", "turnId": "turn-1", "itemId": "ui-1", "isBlocking": true, "autoResolutionMs": null,
        "questions": [{"id": "db", "header": "Database", "question": "Which database?", "isOther": true, "isSecret": false,
                       "options": [{"label": "Postgres", "description": ""}, {"label": "SQLite", "description": ""}]}]}}));
    let card = client_request(&outs, "session/request_permission");
    // The card answers with its first allow option and the words in `answers`.
    let outs = translator.from_client(&json!({"id": card["id"], "result": {"outcome": {
        "outcome": "selected", "optionId": "option-0",
        "_meta": {"updatedInput": {"answers": {"db": {"answers": ["DuckDB"]}}}}}}}));
    let reply = outs
        .iter()
        .find_map(|o| match o {
            Out::Server(m) if m["id"] == 99 => Some(m.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(reply["result"], json!({"answers": {"db": {"answers": ["DuckDB"]}}}));
}

fn sync_request(tr: &Translator, questions: Value) -> Vec<Out> {
    tr.from_server(&json!({"id": 99, "method": "item/tool/requestUserInput", "params": {
        "threadId": "t", "turnId": "turn-1", "itemId": "q", "questions": questions
    }}))
}

fn sync_result(outs: &[Out]) -> &Value {
    let [Out::Server(reply)] = outs else { panic!("expected one Codex reply: {outs:?}") };
    assert_eq!(reply["id"], 99);
    &reply["result"]["answers"]
}

#[test]
fn acpmux_sync_answers_override_the_permission_label() {
    for text in ["Summer", "a rainy day"] {
        let tr = setup();
        let req = sync_request(
            &tr,
            json!([{"id":"season","question":"Which?","isOther":true,
            "options":[{"label":"Spring"},{"label":"Summer"}]}]),
        );
        let card = client_request(&req, "session/request_permission");
        let given = json!({"season":{"answers":[text]}});
        assert_eq!(sync_result(&answer(&tr, &card, "option-0", given.clone())), &given);
    }
}

#[test]
fn acpmux_sync_multiple_items_and_free_text_keep_their_ids() {
    let tr = setup();
    let req = sync_request(
        &tr,
        json!([
            {"id":"db","question":"Which?","options":[{"label":"PG"},{"label":"SQLite"}]},
            {"id":"why","question":"Why?","options":null}
        ]),
    );
    let card = client_request(&req, "session/request_permission");
    let given = json!({"db":{"answers":["SQLite"]},"why":{"answers":["offline"]}});
    let option = card["params"]["options"][0]["optionId"].as_str().unwrap();
    assert_eq!(sync_result(&answer(&tr, &card, option, given.clone())), &given);
}

#[test]
fn malformed_or_declined_answers_never_pick_a_default() {
    for (option, given) in [("option-0", json!({"q":{"answers":[]}})), ("unknown", json!({"q":{"answers":["x"]}}))] {
        let tr = setup();
        let req = sync_request(&tr, json!([{"id":"q","question":"Which?","options":[{"label":"First"}]}]));
        let card = client_request(&req, "session/request_permission");
        assert_eq!(sync_result(&answer(&tr, &card, option, given)), &json!({}));
    }
    let tr = setup();
    let secret = sync_request(&tr, json!([{"id":"key","question":"Secret","isSecret":true}]));
    assert_eq!(sync_result(&secret), &json!({}));
}

#[test]
fn an_option_only_client_still_picks_a_label() {
    let tr = setup();
    let req = sync_request(&tr, json!([{"id":"q","question":"Which?","options":[{"label":"A"},{"label":"B"}]}]));
    let card = client_request(&req, "session/request_permission");
    assert_eq!(sync_result(&answer(&tr, &card, "option-1", Value::Null)), &json!({"q":{"answers":["B"]}}));
}

#[test]
fn failed_answer_start_reopens_the_original_card_for_retry() {
    for message in ["request refused", "thread already has an active turn"] {
        let tr = setup();
        let card = ask(&tr);
        let start = server_requests(&answer(&tr, &card, "answer", json!({"q0":{"answers":["Summer"]}})), "turn/start");
        let failed = tr.from_server(&json!({"id":start[0]["id"],"error":{"code":-32600,"message":message}}));
        assert!(server_requests(&failed, "turn/start").is_empty());
        let retry = client_request(&failed, "session/request_permission");
        assert_ne!(retry["id"], card["id"]);
        assert_eq!(retry["params"]["toolCall"]["rawInput"], card["params"]["toolCall"]["rawInput"]);
        let resent = answer(&tr, &retry, "answer", json!({"q0":{"answers":["Winter"]}}));
        let [start] = server_requests(&resent, "turn/start").try_into().unwrap();
        assert_eq!(envelope(&start["params"]["input"])[0]["answer"], "Winter");
    }
}

#[test]
fn load_only_restores_current_questions_once() {
    let tr = setup();
    let mut old = async_item();
    old["id"] = json!("old");
    let history = json!([{"status":"completed","items":[old]}, {"status":"completed","items":[async_item()]}]);
    let mut out = vec![];
    tr.lock().replay("t", Some(&history), &mut out);
    tr.lock().replay("t", Some(&history), &mut out);
    let cards = out.iter().filter(|o| matches!(o, Out::Client(m) if m["method"]=="session/request_permission")).count();
    assert_eq!(cards, 1);
    assert_eq!(client_request(&out, "session/request_permission")["params"]["toolCall"]["toolCallId"], "call_season");
    for finished in [
        json!([{"status":"interrupted","items":[async_item()]}]),
        json!([{"status":"completed","items":[async_item(), {"type":"userMessage","content":[{"type":"text","text":"moved on"}]}]}]),
    ] {
        let tr = setup();
        let mut out = vec![];
        tr.lock().replay("t", Some(&finished), &mut out);
        assert!(tr.lock().async_asks.is_empty());
    }
}

#[test]
fn replay_preserves_other_cards_and_withdraws_obsolete_requests() {
    let tr = setup();
    let first = ask(&tr);
    let mut other = async_item();
    other["id"] = json!("second");
    let reply = async_questions::render(&[async_questions::reply_entry("call_season", 0, "Which?", "Summer")]);
    let history = json!([{"status":"completed","items":[async_item(),other,{"type":"userMessage","content":[{"type":"text","text":reply}]}]}]);
    let mut out = vec![];
    tr.lock().replay("t", Some(&history), &mut out);
    assert_eq!(client_request(&out, "$/cancel_request")["params"]["requestId"], first["id"]);
    let second = client_request(&out, "session/request_permission");
    assert_eq!(second["params"]["toolCall"]["toolCallId"], "second");
    assert!(
        server_requests(&answer(&tr, &first, "answer", json!({"q0":{"answers":["Spring"]}})), "turn/start").is_empty()
    );
    tr.lock().replay("t", Some(&json!([{"status":"interrupted","items":[async_item()]}])), &mut out);
    assert!(tr.lock().async_asks.is_empty());
}

#[test]
fn an_unsupported_or_skipped_card_is_not_requested_in_a_loop() {
    for option in ["answer", "skip"] {
        let tr = setup();
        let card = ask(&tr);
        assert!(answer(&tr, &card, option, Value::Null).is_empty());
        let mut out = vec![];
        tr.lock().replay("t", Some(&json!([{"status":"completed","items":[async_item()]}])), &mut out);
        assert!(tr.lock().async_asks.is_empty());
    }
}

#[test]
fn an_answer_in_its_own_turn_does_not_expire_an_unrelated_card() {
    let tr = setup();
    let mut other = async_item();
    other["id"] = json!("second");
    let reply = async_questions::render(&[async_questions::reply_entry("call_season", 0, "Which?", "Summer")]);
    let history = json!([{"status":"completed","items":[async_item(),other]},
        {"status":"completed","items":[{"type":"userMessage","content":[{"type":"text","text":reply}]}]}]);
    let mut out = vec![];
    tr.lock().replay("t", Some(&history), &mut out);
    assert_eq!(client_request(&out, "session/request_permission")["params"]["toolCall"]["toolCallId"], "second");
    assert_eq!(tr.lock().async_asks.len(), 1);
}

#[test]
fn refusing_a_new_prompt_preserves_the_previous_card() {
    let tr = setup();
    let card = ask(&tr);
    let sent = tr.from_client(&json!({"id":8, "method":"session/prompt", "params":{
        "sessionId":"t", "prompt":[{"type":"text","text":"Check the logs"}]}}));
    let [start] = server_requests(&sent, "turn/start").try_into().unwrap();
    tr.from_server(&json!({"id":start["id"], "error":{"code":-32602,"message":"Rejected"}}));
    let replied = answer(&tr, &card, "answer", json!({"q0":{"answers":["Summer"]}}));
    let [retry] = server_requests(&replied, "turn/start").try_into().expect("the original card still accepts answers");
    assert_eq!(envelope(&retry["params"]["input"])[0]["answer"], "Summer");
}

#[test]
fn a_steer_in_the_same_turn_does_not_expire_a_card_on_reload() {
    let tr = setup();
    let prompt = |text: &str| json!({"type":"userMessage","content":[{"type":"text","text":text}]});
    let history =
        json!([{"status":"inProgress","items":[prompt("Plan it"),async_item(),prompt("Check the logs too")]}]);
    let mut out = vec![];
    tr.lock().replay("t", Some(&history), &mut out);
    let card = client_request(&out, "session/request_permission");
    assert_eq!(card["params"]["toolCall"]["toolCallId"], "call_season");
    let moved = json!([history[0], {"status":"completed","items":[prompt("A new turn")]}]);
    out.clear();
    tr.lock().replay("t", Some(&moved), &mut out);
    assert_eq!(client_request(&out, "$/cancel_request")["params"]["requestId"], card["id"]);
}

#[test]
fn a_blank_question_cannot_block_answers_to_visible_items() {
    let tr = setup();
    let mut item = async_item();
    item["questions"] = json!([{"title":" "},{"title":"Which season?"}]);
    let out = tell(&tr, "item/completed", json!({"threadId":"t","item":item}));
    let card = client_request(&out, "session/request_permission");
    let sent = answer(&tr, &card, "answer", json!({"q1":{"answers":["Summer"]}}));
    let [start] = server_requests(&sent, "turn/start").try_into().expect("only visible questions require answers");
    let entries = envelope(&start["params"]["input"]);
    assert_eq!(entries.as_array().unwrap().len(), 1);
    assert_eq!(entries[0]["questionItemId"], async_questions::question_item_id("call_season", 1));
    assert_eq!(entries[0]["answer"], "Summer");
}

#[test]
fn starting_notification_expires_old_cards_only_once() {
    let tr = setup();
    let old = ask(&tr);
    let sent = tr.from_client(&json!({"id":8, "method":"session/prompt", "params":{
        "sessionId":"t", "prompt":[{"type":"text","text":"Continue"}]}}));
    let [start] = server_requests(&sent, "turn/start").try_into().unwrap();
    let out = tell(&tr, "turn/started", json!({"threadId":"t","turn":{"id":"turn-2"}}));
    assert_eq!(client_request(&out, "$/cancel_request")["params"]["requestId"], old["id"]);
    let mut item = async_item();
    item["id"] = json!("new");
    tell(&tr, "item/completed", json!({"threadId":"t","item":item}));
    tr.from_server(&json!({"id":start["id"],"result":{"turn":{"id":"turn-2"}}}));
    assert!(tr.lock().async_asks.values().any(|ask| ask.item == "new"));
}
