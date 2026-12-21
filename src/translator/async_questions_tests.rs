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
    let mut outcome = json!({"outcome": "selected", "optionId": option});
    if !answers.is_null() {
        outcome["_meta"] = json!({"updatedInput": {"questions": card["params"]["toolCall"]["rawInput"]["questions"], "answers": answers}});
    }
    translator.from_client(&json!({"jsonrpc": "2.0", "id": card["id"], "result": {"outcome": outcome}}))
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
    let cancel = client_request(&outs, "$/cancel_request");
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
