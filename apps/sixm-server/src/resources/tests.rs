//! The default chat resource, run for real: its server script in this
//! host with a live server and clients, its client script in a VM with the
//! game's functions stood in for.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use larp_net::server::{ServerOptions, start};
use larp_net::{Client, Event, Identity, PlayerState};
use serde_json::json;

use super::*;

fn shipped() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources")
}

fn wait(c: &Client, ms: u64) -> Vec<Event> {
    let until = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while Instant::now() < until {
        out.extend(c.events());
        std::thread::sleep(Duration::from_millis(10));
    }
    out
}

/// The chat lines (`chat:add`) among `events`: (kind, author, text).
fn said(events: &[Event]) -> Vec<(String, String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Script { name, args } if name == "chat:add" => {
                let m = &args[0];
                Some((m["kind"].as_str()?.to_owned(), m["author"].as_str().unwrap_or("").to_owned(), m["text"].as_str()?.to_owned()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn the_chat_resource_routes_lines() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let l = log.clone();
    let resources = Resources::start(&server, shipped(), Admins::default(), move |line| l.lock().unwrap().push(line));
    assert!(resources.console("resources").contains("chat 1.4: running, sent to players"), "{}", resources.console("resources"));
    let addr = server.addr.to_string();

    let a = Client::connect(&addr, "alice", Identity::generate().unwrap()).unwrap();
    let e = wait(&a, 500);
    assert!(e.iter().any(|e| matches!(e, Event::Resources(r) if r.iter().any(|r| r.name == "chat"))), "told to run chat: {e:?}");
    let sugg = e.iter().find_map(|e| match e {
        Event::Script { name, args } if name == "chat:suggestions" => Some(args[0].clone()),
        _ => None,
    });
    let sugg = sugg.expect("suggestions at join");
    let names: Vec<&str> = sugg.as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
    assert!(names.contains(&"me") && names.contains(&"w") && !names.contains(&"say"), "the restricted /say is not suggested: {names:?}");
    // /help <command> has something to say for every one of them.
    let bare: Vec<&str> = sugg.as_array().unwrap().iter()
        .filter(|s| s["usage"].as_str().is_none_or(str::is_empty) || s["details"].as_array().is_none_or(Vec::is_empty))
        .filter_map(|s| s["name"].as_str()).collect();
    assert!(bare.is_empty(), "every command says how it is typed and what its values mean: {bare:?}");

    let b = Client::connect(&addr, "bob", Identity::generate().unwrap()).unwrap();
    let c = Client::connect(&addr, "carol", Identity::generate().unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let ib = b.view().id.unwrap();
    for (cl, x) in [(&a, 0.0), (&b, 10.0), (&c, 500.0)] {
        cl.send_state(PlayerState { seq: 1, pos: [x, 0.0, 0.0], ..PlayerState::default() });
    }
    std::thread::sleep(Duration::from_millis(300));
    a.events();
    b.events();
    c.events();

    a.emit("chat:message", vec![json!("  hello\u{7} all  ")]);
    a.command("me waves");
    a.command("l close by");
    a.command(&format!("w #{ib} just you"));
    let (la, lb, lc) = (said(&wait(&a, 500)), said(&wait(&b, 10)), said(&wait(&c, 10)));
    let all = ("say".to_owned(), "alice".to_owned(), "hello all".to_owned());
    let me = ("me".to_owned(), "alice".to_owned(), "waves".to_owned());
    let near = ("near".to_owned(), "alice".to_owned(), "close by".to_owned());
    let whisper = ("whisper".to_owned(), "alice".to_owned(), "just you".to_owned());
    assert_eq!(lb, vec![all.clone(), me.clone(), near.clone(), whisper.clone()]);
    assert_eq!(la, lb, "the sender sees its own lines");
    assert_eq!(lc, vec![all, me], "carol is far, and not whispered to");

    // b answers with /r; a sees it.
    b.command("r got it");
    assert!(said(&wait(&a, 400)).contains(&("whisper".to_owned(), "bob".to_owned(), "got it".to_owned())));

    // A burst past the limit: five pass (one was used above), then a line.
    for i in 0..8 {
        c.emit("chat:message", vec![json!(format!("line {i}"))]);
    }
    let lc = said(&wait(&c, 500));
    assert_eq!(lc.iter().filter(|l| l.0 == "say").count(), 5, "{lc:?}");
    assert!(lc.iter().any(|l| l.0 == "system" && l.2.contains("too fast")));

    // Not for players: /say (restricted). For the console: yes.
    c.command("say hi");
    assert!(wait(&c, 300).iter().any(|e| matches!(e, Event::Notice(t) if t.contains("admin"))));
    assert_eq!(resources.console("say from the console"), "");
    assert!(said(&wait(&a, 300)).contains(&("server".to_owned(), "server".to_owned(), "from the console".to_owned())));
    c.command("nothing here");
    assert!(wait(&c, 300).iter().any(|e| matches!(e, Event::Notice(t) if t.contains("unknown command /nothing"))));

    // A leave is said.
    drop(c);
    std::thread::sleep(Duration::from_millis(200));
    assert!(said(&wait(&a, 1500)).iter().any(|l| l.2 == "carol left"));

    // A restart sends the same files again: nothing changes for players.
    assert!(resources.console("restart chat").contains("restarted"));
    assert!(!wait(&a, 300).iter().any(|e| matches!(e, Event::Started(_))));
    assert!(resources.console("stop chat").contains("stopped"));
    assert!(wait(&a, 300).contains(&Event::Stopped("chat".into())));
    drop((a, b, server));
}

#[test]
fn voice_resource_controls_range_and_live_start_stop() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let opts = ServerOptions { bind:"127.0.0.1:0".parse().unwrap(), max_players:8, ..Default::default() };
    let server = rt.block_on(start(opts, |_| {})).unwrap();
    let host = Resources::start(&server, shipped(), Admins::default(), |l| eprintln!("{l}"));
    assert!(host.console("resources").contains("voice 1.4: running, sent to players"));
    let join = |name, x| {
        let c = Client::connect(&server.addr.to_string(), name, Identity::generate().unwrap()).unwrap();
        let events = wait(&c, 350);
        assert!(events.iter().any(|e|matches!(e, Event::Resources(r) if r.iter().any(|r|r.name=="voice"))));
        c.send_state(PlayerState { seq:1, pos:[x,0.0,0.0], ..PlayerState::default() });
        c
    };
    let (a, b) = (join("voice talker", 0.0), join("voice listener", 10.0));
    let _ = wait(&b, 350);
    a.command("voicerange whisper");
    let notices = wait(&a, 350);
    assert!(notices.iter().any(|e|matches!(e, Event::Notice(t) if t.contains("whisper (8 m)"))));
    a.send_voice(1, vec![0x61, 128]);
    let _ = wait(&b, 250);
    assert!(b.take_voice().is_empty());
    a.command("voicerange shout");
    let notices = wait(&a, 350);
    assert!(notices.iter().any(|e|matches!(e, Event::Notice(t) if t.contains("shout (60 m)"))));
    a.send_voice(2, vec![0x61, 128]);
    let _ = wait(&b, 350);
    assert_eq!(b.take_voice().len(), 1);
    assert!(host.console("stop voice").contains("stopped"));
    a.send_voice(3, vec![0x61, 128]);
    let events = wait(&b, 350);
    assert!(events.contains(&Event::Stopped("voice".into())));
    assert!(b.take_voice().is_empty());
    assert!(host.console("start voice").contains("started"));
    let events = wait(&b, 350);
    assert!(events.iter().any(|e|matches!(e, Event::Started(r) if r.name=="voice")));
    a.send_voice(4, vec![0x61, 128]);
    let _ = wait(&b, 350);
    assert_eq!(b.take_voice().len(), 1);
}

/// Another resource puts players on a voice channel by event; a player's
/// client cannot, and stopping voice clears the channels.
#[test]
fn another_resource_joins_players_to_voice_channels() {
    let root = std::env::temp_dir().join(format!("sixm-voice-channels-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("voice")).unwrap();
    std::fs::create_dir_all(root.join("radio")).unwrap();
    std::fs::create_dir_all(root.join("voice/ui")).unwrap();
    for file in ["resource.toml", "server.luau", "client.luau", "ui/index.html", "ui/voicemap.css", "ui/voicemap.js", "ui/voicelist.css", "ui/voicelist.js"] {
        std::fs::copy(shipped().join("voice").join(file), root.join("voice").join(file)).unwrap();
    }
    std::fs::write(root.join("radio/resource.toml"), "server_scripts = [\"server.luau\"]\n").unwrap();
    let script = "register_command(\"tune\", function(src, args) emit(\"voice:join\", src, tonumber(args[1])) end)\n\
        register_command(\"untune\", function(src, args) emit(\"voice:leave\", src, tonumber(args[1])) end)\n";
    std::fs::write(root.join("radio/server.luau"), script).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let l = log.clone();
    let host = Resources::start(&server, root.clone(), Admins::default(), move |line| l.lock().unwrap().push(line));
    assert!(host.console("resources").contains("radio") && host.console("resources").contains("voice"));
    let join = |name: &str, x: f32| {
        let c = Client::connect(&server.addr.to_string(), name, Identity::generate().unwrap()).unwrap();
        until("joined", || c.view().id.is_some());
        c.send_state(PlayerState { seq: 1, pos: [x, 0.0, 0.0], ..PlayerState::default() });
        c
    };
    let (talker, far, near) = (join("talker", 0.0), join("far", 100.0), join("near", 5.0));
    let handle = server.handle();
    let id = |c: &Client| c.view().id.unwrap();
    until("positions", || [&talker, &far, &near].iter().all(|c| handle.player(id(c)).is_some_and(|p| p.1.is_some())));
    // Waits for `near`, who is always in range, to hear the frame sent after `seq`.
    let heard_by_near = |seq: u32| {
        talker.send_voice(seq, vec![0x61, 128]);
        until("near hears", || near.view().voice.iter().any(|v| v.1 == seq));
        near.take_voice();
    };

    // A player's client cannot put itself on a channel: only scripts' `emit` reaches the handler.
    far.emit("voice:join", vec![json!(id(&far)), json!(1)]);
    until("the event is dropped", || log.lock().unwrap().iter().any(|l| l.contains("sent event `voice:join`")));
    talker.command("tune 1");
    heard_by_near(1);
    assert!(far.take_voice().is_empty(), "the client's own join did nothing");

    // A resource's join does.
    far.command("tune 1");
    until("far on the channel", || { talker.send_voice(2, vec![0x61, 128]); std::thread::sleep(Duration::from_millis(20)); !far.view().voice.is_empty() });
    far.take_voice();
    // Not a channel they did not join, nor after they leave.
    far.command("untune 1");
    let mut seq = 10;
    until("far off the channel", || {
        far.take_voice();
        seq += 1;
        heard_by_near(seq);
        far.take_voice().is_empty()
    });

    // Stopping voice clears the channels: after a restart they are not on one.
    far.command("tune 1");
    until("far on again", || { talker.send_voice(4, vec![0x61, 128]); std::thread::sleep(Duration::from_millis(20)); !far.view().voice.is_empty() });
    assert!(host.console("restart voice").contains("restarted"));
    far.take_voice();
    near.take_voice();
    heard_by_near(5);
    assert!(far.take_voice().is_empty(), "the restart cleared the channel");
    drop((talker, far, near));
    let _ = std::fs::remove_dir_all(root);
}

/// A script reads the weapon a player holds from `player(id).weapon` and
/// `players()`: hex, as their last state said it, absent when none is known.
#[test]
fn scripts_read_the_weapon_a_player_holds() {
    let root = std::env::temp_dir().join(format!("sixm-held-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("held")).unwrap();
    std::fs::write(root.join("held/resource.toml"), "server_scripts = [\"server.luau\"]\n").unwrap();
    let script = r#"register_command("held", function(src, args)
    local of = tonumber(args[1])
    local listed = nil
    for _, p in ipairs(players()) do if p.id == of then listed = p.weapon end end
    net.emit(src, "held:is", tostring(player(of).weapon), tostring(listed))
end)
"#;
    std::fs::write(root.join("held/server.luau"), script).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let _host = Resources::start(&server, root.clone(), Admins::default(), |_| {});
    let handle = server.handle();
    let join = |name: &str| {
        let c = Client::connect(&server.addr.to_string(), name, Identity::generate().unwrap()).unwrap();
        until("joined", || c.view().id.is_some());
        c
    };
    let (asker, holder) = (join("asker"), join("holder"));
    let holder_id = holder.view().id.unwrap();
    // What `player(id).weapon` and the `players()` entry gave for `holder`.
    let ask = || {
        asker.command(&format!("held {holder_id}"));
        let mut answer = None;
        until("an answer", || {
            for e in asker.events() {
                if let Event::Script { name, args } = e {
                    if name == "held:is" {
                        answer = Some((args[0].as_str().unwrap().to_owned(), args[1].as_str().unwrap().to_owned()));
                    }
                }
            }
            answer.is_some()
        });
        answer.unwrap()
    };
    let nothing = || ("nil".to_owned(), "nil".to_owned());
    assert_eq!(ask(), nothing(), "no state yet");
    holder.send_state(PlayerState { seq: 1, weapon: 0x362c_337e, ..PlayerState::default() });
    until("the weapon", || handle.weapon(holder_id).is_some());
    assert_eq!(ask(), ("362c337e".to_owned(), "362c337e".to_owned()), "hex, no prefix, in both");
    // Their game can say any 64 bits; a Lua number could not hold them, so it is text.
    holder.send_state(PlayerState { seq: 2, weapon: u64::MAX, ..PlayerState::default() });
    until("any bits", || handle.weapon(holder_id) == Some(u64::MAX));
    assert_eq!(ask().0, "ffffffffffffffff");
    holder.send_state(PlayerState { seq: 3, weapon: 0, ..PlayerState::default() });
    until("none known", || handle.weapon(holder_id).is_none());
    assert_eq!(ask(), nothing(), "0 is none known: absent");
    drop((asker, holder));
    let _ = std::fs::remove_dir_all(root);
}

/// Only `player` and `players` carry the weapon: a player record built
/// without it, as the events' are, has none, and nothing is added for 0.
#[test]
fn the_weapon_is_added_only_where_it_is_read() {
    let info = larp_net::PlayerInfo { id: 3, name: "n".into(), key: "k".into(), fluxer: None };
    let mut record = player_json(&info, None, Some(0), None, None);
    assert!(record.get("weapon").is_none(), "an event's record");
    with_weapon(&mut record, None);
    assert!(record.get("weapon").is_none(), "none known");
    with_weapon(&mut record, Some(0x362c_337e));
    assert_eq!(record["weapon"], json!("362c337e"));
}

/// The client script with the game's functions stood in for: what it drew
/// and sent.
#[derive(Default)]
struct Game {
    pressed: Vec<String>,
    typed: String,
    shown: Vec<String>,
    hidden: bool,
    emitted: Vec<(String, Vec<Json>)>,
    executed: Vec<String>,
    capture: bool,
    text: bool,
    /// What the box sent its page, each as the game's page takes it.
    page: Vec<Json>,
}

fn client_vm() -> (Vm, Rc<RefCell<Game>>) {
    client_vm_with("")
}

/// The same, with `setup` run first: for what the game's page and clock add.
fn client_vm_with(setup: &str) -> (Vm, Rc<RefCell<Game>>) {
    let dir = shipped().join("chat");
    let vm = Vm::new("chat", Limits::CLIENT, |l| eprintln!("{l}")).unwrap();
    let g = Rc::new(RefCell::new(Game::default()));
    let s = g.clone();
    vm.function("input", "pressed", move |_, k: String| Ok(s.borrow().pressed.contains(&k))).unwrap();
    let s = g.clone();
    vm.function("input", "typed", move |_, ()| Ok(std::mem::take(&mut s.borrow_mut().typed))).unwrap();
    let s = g.clone();
    vm.function("input", "capture", move |_, on: bool| {
        s.borrow_mut().capture = on;
        Ok(())
    })
    .unwrap();
    let s = g.clone();
    vm.function("input", "text", move |_, on: bool| {
        s.borrow_mut().text = on;
        Ok(())
    })
    .unwrap();
    let s = g.clone();
    vm.function("ui", "show", move |_, (surface, columns, rows): (String, u16, mlua::Table)| {
        assert_eq!((surface.as_str(), columns), ("left", 64));
        let mut lines = Vec::new();
        for row in rows.sequence_values::<mlua::Table>() {
            let row = row?;
            let mut line = String::new();
            for span in row.raw_get::<mlua::Table>("spans")?.sequence_values::<mlua::Table>() {
                let span = span?;
                let col = span.raw_get::<f64>(1)? as usize;
                while line.chars().count() < col {
                    line.push(' ');
                }
                line.push_str(&span.raw_get::<String>(2)?);
            }
            lines.push(line);
        }
        s.borrow_mut().shown = lines;
        Ok(true)
    })
    .unwrap();
    let s = g.clone();
    vm.function("ui", "hide", move |_, _: String| {
        s.borrow_mut().hidden = true;
        Ok(())
    })
    .unwrap();
    let s = g.clone();
    vm.function("net", "emit", move |lua, (name, args): (String, Variadic<Value>)| {
        s.borrow_mut().emitted.push((name, to_json(lua, args)?));
        Ok(())
    })
    .unwrap();
    let s = g.clone();
    vm.function("", "execute", move |_, line: String| {
        s.borrow_mut().executed.push(line);
        Ok(())
    })
    .unwrap();
    vm.function("", "me", |lua, ()| sixm_script::to_lua(lua, &json!({"id": 1, "name": "alice"}))).unwrap();
    // The game's own check of a message to a page, so one too big is an error.
    let s = g.clone();
    vm.function("", "SendNUIMessage", move |_, v: Value| {
        s.borrow_mut().page.push(sixm_script::nui::message(v)?);
        Ok(true)
    })
    .unwrap();
    if !setup.is_empty() {
        vm.load("setup", setup).unwrap();
    }
    vm.load("client.luau", &std::fs::read_to_string(dir.join("client.luau")).unwrap()).unwrap();
    (vm, g)
}

fn tick(vm: &Vm, g: &Rc<RefCell<Game>>, pressed: &[&str], typed: &str) {
    {
        let mut g = g.borrow_mut();
        g.pressed = pressed.iter().map(|s| s.to_string()).collect();
        g.typed = typed.to_owned();
    }
    let errors = vm.fire("tick", &[]);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn the_chat_box_types_sends_and_shows() {
    let (vm, g) = client_vm();
    tick(&vm, &g, &[], "");
    assert!(g.borrow().shown.is_empty(), "nothing to show yet");

    // T opens it: keys held, text typed; Backspace mends; Enter sends.
    tick(&vm, &g, &["t"], "");
    assert!(g.borrow().capture && g.borrow().text);
    tick(&vm, &g, &[], "helo");
    tick(&vm, &g, &[], "\u{8}lo wörld");
    assert!(g.borrow().shown.iter().any(|l| l.starts_with("> hello wörld")), "{:?}", g.borrow().shown);
    tick(&vm, &g, &[], "\r");
    assert_eq!(g.borrow().emitted, vec![("chat:message".to_owned(), vec![json!("hello wörld")])]);
    assert!(!g.borrow().capture && !g.borrow().text, "closed: the keys are the game's again");

    // / opens it with a /; commands are suggested; a command line runs.
    vm.fire_net("chat:suggestions", None, &[json!([{"name": "me", "help": "an action"}, {"name": "w", "help": "whisper"}])]);
    tick(&vm, &g, &["slash"], "");
    tick(&vm, &g, &[], "m");
    assert!(g.borrow().shown.iter().any(|l| l.contains("/me") && l.contains("an action")), "{:?}", g.borrow().shown);
    tick(&vm, &g, &[], "e waves\r");
    assert_eq!(g.borrow().executed, vec!["me waves"]);

    // Up brings back what was sent; Esc closes without sending.
    tick(&vm, &g, &["t"], "");
    tick(&vm, &g, &["up"], "");
    assert!(g.borrow().shown.iter().any(|l| l.starts_with("> /me waves")), "{:?}", g.borrow().shown);
    tick(&vm, &g, &[], "\u{1b}");
    assert_eq!(g.borrow().executed.len(), 1);

    // Lines from the server, wrapped to the box, coloured by kind.
    let long = "word ".repeat(30);
    vm.fire_net("chat:add", None, &[json!({"kind": "say", "author": "bob", "author_id": 2, "color": [1, 2, 3], "text": long.trim()})]);
    vm.fire_net("chat:add", None, &[json!({"kind": "whisper", "author": "alice", "author_id": 1, "to_name": "bob", "text": "psst"})]);
    tick(&vm, &g, &[], "");
    let shown = g.borrow().shown.clone();
    assert!(shown[0].starts_with("bob: word word"), "{shown:?}");
    assert!(shown.iter().all(|l| l.chars().count() <= 64), "{shown:?}");
    assert!(shown.iter().any(|l| l == "(to bob) psst"), "our own whisper: {shown:?}");

    // /clear is the box's own; the server's commands go on.
    assert!(vm.command("clear", 1, &[], "clear").is_some());
    tick(&vm, &g, &[], "");
    assert!(g.borrow().hidden, "nothing left to show");
}

/// A page that is ready and takes the box's focus, and a clock the test
/// moves (`CLOCK`), for the box in its page form.
const PAGE: &str = r#"
    CLOCK = 0
    function now() return CLOCK end
    local callbacks = {}
    function IsNuiReady() return true end
    function SetNuiFocus() return true end
    function SetNuiFocusKeepInput() end
    function RegisterNUICallback(name, f) callbacks[name] = f end
    function page_call(name, data) local out; callbacks[name](data, function(r) out = r end); return out end
"#;

/// Closes the box and opens it again with the page, so it sends all it has;
/// gives what it sent.
fn reopen(vm: &Vm, g: &Rc<RefCell<Game>>) -> Json {
    vm.eval("return page_call('server-chat', {action = 'close'})").unwrap();
    vm.eval("CLOCK = CLOCK + 1").unwrap();
    tick(vm, g, &["t"], "");
    g.borrow().page.last().unwrap().clone()
}

/// The names the page was told of, in order.
fn page_commands(sent: &Json) -> Vec<String> {
    sent["commands"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_owned()).collect()
}

/// What another script's `TriggerEvent("chat:addSuggestion", ...)` does here.
fn suggest(vm: &Vm, args: Json) {
    let errors = vm.fire("chat:addSuggestion", args.as_array().unwrap());
    assert!(errors.is_empty(), "{errors:?}");
}

/// What `/help <name>` writes, read back from the box emptied first: its
/// twelve rows from the top, or the last twelve.
fn help_rows(vm: &Vm, g: &Rc<RefCell<Game>>, name: &str, from_top: bool) -> Vec<String> {
    assert!(vm.fire("chat:clear", &[]).is_empty());
    assert!(vm.command("help", 1, &[name.into()], &format!("help {name}")).unwrap().is_ok());
    tick(vm, g, &["t"], "");
    for _ in 0..if from_top { 10 } else { 0 } {
        tick(vm, g, &["pageup"], "");
    }
    let shown = g.borrow().shown.clone();
    tick(vm, g, &[], "\u{1b}");
    // Without its title row and the line being typed.
    shown[1..shown.len() - 1].to_vec()
}

fn help_for(vm: &Vm, g: &Rc<RefCell<Game>>, name: &str) -> Vec<String> {
    help_rows(vm, g, name, true)
}

#[test]
fn scripts_suggest_commands_in_the_chat_box() {
    // The game's `commands()` is the running resources' own: here, /help.
    let (vm, g) = client_vm_with("function commands() return { { name = 'help', help = 'real', usage = '/help [command]' } } end");
    vm.fire_net("chat:suggestions", None, &[json!([{"name": "me", "help": "an action"}])]);
    // FiveM's call: a slash and capitals are allowed; parameters are words
    // with a help each.
    suggest(&vm, json!(["/Heal", "revive a player", [{"name": "id", "help": "who"}, {"name": "amount"}]]));
    tick(&vm, &g, &["slash"], "");
    tick(&vm, &g, &[], "he");
    let shown = g.borrow().shown.clone();
    assert!(shown.iter().any(|l| l.contains("/heal") && l.contains("revive a player")), "{shown:?}");
    // The server's list is there next to it, and the server's list arriving
    // again does not take the suggestion away.
    tick(&vm, &g, &[], "\u{8}\u{8}m");
    assert!(g.borrow().shown.iter().any(|l| l.contains("/me") && l.contains("an action")), "{:?}", g.borrow().shown);
    vm.fire_net("chat:suggestions", None, &[json!([{"name": "w", "help": "whisper"}])]);
    tick(&vm, &g, &[], "\u{8}h");
    assert!(g.borrow().shown.iter().any(|l| l.contains("/heal")), "{:?}", g.borrow().shown);
    tick(&vm, &g, &[], "\u{1b}");
    // /help says how to type it.
    assert_eq!(help_for(&vm, &g, "heal"), ["/heal <id> <amount>", "  revive a player", "  id: who", "  amount"]);

    // The same name again says it anew; taking it back removes it; taking
    // back what is not there changes nothing.
    suggest(&vm, json!(["heal", "bring someone round"]));
    assert_eq!(help_for(&vm, &g, "heal"), ["/heal", "  bring someone round"]);
    for name in ["/HEAL", "/heal", "never-added"] {
        assert!(vm.fire("chat:removeSuggestion", &[json!(name)]).is_empty());
    }
    assert_eq!(help_for(&vm, &g, "heal").last().unwrap(), "No command /heal. /help lists them.");

    // It replaces the server's entry of its name, but not a command a script
    // here registers (/help is the box's own).
    vm.fire_net("chat:suggestions", None, &[json!([{"name": "kit", "help": "the server's"}])]);
    suggest(&vm, json!(["kit", "the script's"]));
    suggest(&vm, json!(["help", "not the real one"]));
    assert_eq!(help_for(&vm, &g, "kit"), ["/kit", "  the script's"]);
    assert_eq!(help_for(&vm, &g, "help")[0], "/help [command]");

    // The server's script can send the same events to this game.
    vm.fire_net("chat:addSuggestion", None, &[json!("/warp"), json!("go to a place")]);
    assert_eq!(help_for(&vm, &g, "warp"), ["/warp", "  go to a place"]);
    vm.fire_net("chat:removeSuggestion", None, &[json!("warp")]);
    assert_eq!(help_for(&vm, &g, "warp").last().unwrap(), "No command /warp. /help lists them.");
}

#[test]
fn what_is_not_a_usable_suggestion_is_ignored() {
    let (vm, g) = client_vm_with(PAGE);
    tick(&vm, &g, &["t"], "");
    let own = page_commands(g.borrow().page.last().unwrap());
    // Not a name: empty, two words, a control character, too long, not text.
    for name in [json!(""), json!("/"), json!("two words"), json!("a\tb"), json!("x".repeat(49)), json!(5), json!(null), json!(["a"])] {
        suggest(&vm, json!([name, "help"]));
    }
    assert_eq!(page_commands(&reopen(&vm, &g)), own);
    // The longest name fits, and is not case sensitive.
    suggest(&vm, json!(["X".repeat(48), "help"]));
    assert!(page_commands(&reopen(&vm, &g)).contains(&"x".repeat(48)));
}

#[test]
fn a_suggestions_text_is_cut_to_size() {
    let (vm, g) = client_vm();
    // The box wraps a long line into rows: compare them without spaces.
    let joined = |rows: &[String]| rows.concat().replace(' ', "");
    // Help is cut to 128 characters (not bytes).
    suggest(&vm, json!(["wordy", "é".repeat(200)]));
    let rows = help_for(&vm, &g, "wordy");
    assert_eq!((rows[0].as_str(), joined(&rows[1..])), ("/wordy", "é".repeat(128)));
    // Parameters are cut to 16, and the list of them is what /help lists.
    let params: Vec<Json> = (0..20).map(|i| json!({"name": format!("p{i}")})).collect();
    suggest(&vm, json!(["many", "x", params]));
    let top = joined(&help_for(&vm, &g, "many"));
    let usage = (0..16).map(|i| format!("<p{i}>")).collect::<String>();
    assert!(top.starts_with(&format!("/many{usage}x")), "{top}");
    let end = help_rows(&vm, &g, "many", false);
    assert_eq!(end.last().unwrap(), "  p15", "{end:?}");
    assert!(!end.concat().contains("p16"), "{end:?}");
    // A parameter's name is cut to 32 characters and its help to 128; one
    // that is not a table or has no name is left out; control characters
    // become spaces.
    suggest(&vm, json!(["odd", "a\nb", ["text", 7, {"help": "no name"}, {"name": "ü".repeat(40), "help": "h".repeat(300)}]]));
    let rows = help_for(&vm, &g, "odd");
    assert_eq!(joined(&rows), format!("/odd<{u}>ab{u}:{h}", u = "ü".repeat(32), h = "h".repeat(128)), "{rows:?}");
    assert_eq!(rows[1], "  a b");
    // Not a list of parameters: none.
    suggest(&vm, json!(["plain", "no parameters", "not a list"]));
    assert_eq!(help_for(&vm, &g, "plain"), ["/plain", "  no parameters"]);
}

#[test]
fn help_with_multibyte_text_reaches_the_page_cut_on_a_whole_character() {
    let (vm, g) = client_vm_with(PAGE);
    // The page's message must be valid text: a cut inside a character makes
    // the game refuse it on every tick (tick() fails on that error).
    let mixed = format!("a{}", "é".repeat(100)); // 201 bytes: byte 120 is inside a character
    let russian = "п".repeat(64) + " " + &"р".repeat(63); // 128 characters, 255 bytes
    suggest(&vm, json!(["cut", mixed]));
    suggest(&vm, json!(["russian", russian]));
    let wide = "😀".repeat(128);
    suggest(&vm, json!(["wide", wide]));
    let sent = reopen(&vm, &g);
    let help = |name: &str| {
        let c = sent["commands"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("{name} not sent"));
        c["help"].as_str().unwrap().to_owned()
    };
    // Cut to 120 characters, never inside one.
    for (name, whole) in [("cut", mixed.as_str()), ("russian", russian.as_str()), ("wide", wide.as_str())] {
        let h = help(name);
        assert!(!h.is_empty() && whole.starts_with(&h) && h.chars().count() <= 120, "{name}: {} bytes", h.len());
    }
    // A name of the server's own list is cut on a whole character too.
    vm.fire_net("chat:suggestions", None, &[json!([{"name": "é".repeat(60), "help": "ü".repeat(70)}])]);
    let sent = reopen(&vm, &g);
    assert!(sent["commands"].as_array().unwrap().iter().any(|c| c["name"].as_str().unwrap().starts_with("éé")));
}

#[test]
fn no_more_than_256_suggestions_are_kept_and_the_page_is_told_what_fits() {
    let (vm, g) = client_vm_with(PAGE);
    tick(&vm, &g, &["t"], "");
    let own = page_commands(g.borrow().page.last().unwrap()).len();
    for i in 0..300 {
        suggest(&vm, json!([format!("c{i:03}"), "x"]));
    }
    let names = page_commands(&reopen(&vm, &g));
    assert_eq!(names.len(), own + 256, "{names:?}");
    assert!(names.contains(&"c255".to_owned()) && !names.contains(&"c256".to_owned()));
    // One already there can still change when the list is full; taking one
    // back makes room for a new one.
    suggest(&vm, json!(["c000", "changed"]));
    let sent = reopen(&vm, &g);
    assert_eq!(page_commands(&sent).len(), own + 256);
    assert_eq!(sent["commands"].as_array().unwrap().iter().find(|c| c["name"] == "c000").unwrap()["help"], "changed");
    assert!(vm.fire("chat:removeSuggestion", &[json!("c000")]).is_empty());
    suggest(&vm, json!(["c300", "x"]));
    let names = page_commands(&reopen(&vm, &g));
    assert!(names.contains(&"c300".to_owned()) && !names.contains(&"c000".to_owned()));

    // The page takes 32 KiB a message (the stand-in refuses a bigger one with
    // an error): 256 suggestions with the longest help do not all fit, and
    // what is sent starts at the start of the alphabet.
    let (vm, g) = client_vm_with(PAGE);
    for i in 0..256 {
        suggest(&vm, json!([format!("{}{i:03}", "n".repeat(44)), "h".repeat(128)]));
    }
    tick(&vm, &g, &["t"], "");
    let sent = g.borrow().page.last().unwrap().clone();
    let names = page_commands(&sent);
    assert!(names.len() > 60 && names.len() < own + 256, "{}", names.len());
    assert!(serde_json::to_string(&sent).unwrap().len() < sixm_script::nui::MAX_MESSAGE);
    assert!(names.windows(2).all(|w| w[0] < w[1]), "in order");
}

#[test]
fn a_script_calling_every_frame_adds_neither_work_nor_memory() {
    let (vm, g) = client_vm_with(PAGE);
    suggest(&vm, json!(["heal", "revive"]));
    tick(&vm, &g, &["t"], "");
    let before = g.borrow().page.len();
    // The same suggestion, the removal of one not there and the clearing of
    // an empty box, a thousand times: the page is not sent a thing.
    for _ in 0..1000 {
        suggest(&vm, json!(["/HEAL", "revive"]));
        assert!(vm.fire("chat:removeSuggestion", &[json!("nothere")]).is_empty());
        assert!(vm.fire("chat:clear", &[]).is_empty());
    }
    vm.eval("CLOCK = CLOCK + 1").unwrap();
    tick(&vm, &g, &[], "");
    assert_eq!(g.borrow().page.len(), before);
    // One that says something new is sent once, and replaces the old one.
    suggest(&vm, json!(["heal", "revive them"]));
    vm.eval("CLOCK = CLOCK + 1").unwrap();
    tick(&vm, &g, &[], "");
    assert_eq!(g.borrow().page.len(), before + 1);
    let last = g.borrow().page.last().unwrap().clone();
    let heals: Vec<&Json> = last["commands"].as_array().unwrap().iter().filter(|c| c["name"] == "heal").collect();
    assert_eq!(heals, [&json!({"name": "heal", "help": "revive them"})]);
}

#[test]
fn chat_clear_empties_the_box_and_nothing_else() {
    let (vm, g) = client_vm();
    vm.fire_net("chat:add", None, &[json!({"kind": "system", "text": "one"})]);
    vm.fire_net("chat:add", None, &[json!({"kind": "system", "text": "two"})]);
    tick(&vm, &g, &[], "");
    assert_eq!(g.borrow().shown, ["one", "two"]);
    // From another script here.
    assert!(vm.fire("chat:clear", &[]).is_empty());
    g.borrow_mut().hidden = false;
    tick(&vm, &g, &[], "");
    assert!(g.borrow().hidden, "nothing left to show");
    // From the server's script.
    vm.fire_net("chat:add", None, &[json!({"kind": "system", "text": "three"})]);
    tick(&vm, &g, &[], "");
    assert_eq!(g.borrow().shown, ["three"]);
    vm.fire_net("chat:clear", None, &[]);
    g.borrow_mut().hidden = false;
    tick(&vm, &g, &[], "");
    assert!(g.borrow().hidden);
    // What was sent is still there for Up, and a line after the clear shows.
    tick(&vm, &g, &["t"], "");
    tick(&vm, &g, &[], "hello\r");
    tick(&vm, &g, &["t"], "");
    tick(&vm, &g, &["up"], "");
    assert!(g.borrow().shown.iter().any(|l| l.starts_with("> hello")), "{:?}", g.borrow().shown);
}

#[test]
fn story_players_get_their_own_zone() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let _resources = Resources::start(&server, shipped(), Admins::default(), |_| {});
    let handle = server.handle();
    let addr = server.addr.to_string();
    let free = Client::connect(&addr, "free", Identity::generate().unwrap()).unwrap();
    let story = Client::connect(&addr, "story", Identity::generate().unwrap()).unwrap();
    wait(&free, 500);
    let (f, s) = (free.view().id.unwrap(), story.view().id.unwrap());
    free.emit("sixm:mode", vec![json!(false)]);
    story.emit("sixm:mode", vec![json!(true)]);
    wait(&free, 500);
    assert_eq!((handle.zone(f), handle.zone(s)), (Some(0), Some(1)));
    // Neither crosses over.
    free.command("zone 1");
    story.command("zone 0");
    wait(&free, 500);
    assert_eq!((handle.zone(f), handle.zone(s)), (Some(0), Some(1)));
    // A cutscene is watched alone; free roam has no such zone.
    free.emit("sixm:scene", vec![json!(true)]);
    story.emit("sixm:scene", vec![json!(true)]);
    wait(&free, 500);
    assert_eq!((handle.zone(f), handle.zone(s)), (Some(0), Some(1000 + s)));
    story.emit("sixm:scene", vec![json!(false)]);
    wait(&free, 500);
    assert_eq!(handle.zone(s), Some(1));
    // Story off: back to free roam.
    story.emit("sixm:mode", vec![json!(false)]);
    wait(&free, 500);
    assert_eq!(handle.zone(s), Some(0));
}

#[test]
fn nui_manifest_builds_a_ui_only_hashed_bundle() {
    let dir = std::env::temp_dir().join(format!("sixm-nui-manifest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let unique = dir.join("first.html");
    std::fs::write(&unique, "<p>Hello SixM</p>").unwrap();
    let manifest: Manifest = toml::from_str("ui_page='first.html'\nfiles=['first.html']").unwrap();
    let bundle = client_bundle("welcome", &dir, &manifest, None).unwrap();
    assert!(bundle.is_whole());
    assert!(bundle.scripts.is_empty());
    let (page, assets) = sixm_script::nui::unpack(&bundle.files, &bundle.scripts)
        .unwrap()
        .unwrap();
    assert_eq!(page, "first.html");
    assert_eq!(assets[&page], b"<p>Hello SixM</p>");
    let wrong: Manifest = toml::from_str("ui_page='../first.html'").unwrap();
    assert!(client_bundle("welcome", &dir, &wrong, None).is_err());
    std::fs::remove_file(unique).unwrap();
    let _ = std::fs::remove_dir(dir);
}

/// The same manifest, assets, script, slash command and echo route shipped to authors.
#[test]
fn nui_demo_resource_runs_command_and_callback() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/nui_demo");
    let manifest: Manifest = toml::from_str(&std::fs::read_to_string(dir.join("resource.toml")).unwrap()).unwrap();
    let bundle = client_bundle("nui_demo", &dir, &manifest, None).unwrap();
    let (entry, assets) = sixm_script::nui::unpack(&bundle.files, &bundle.scripts).unwrap().unwrap();
    assert_eq!(entry, "ui/index.html");
    assert!(assets.contains_key("ui/main.js") && assets.contains_key("ui/main.css"));
    assert!(!assets.contains_key("client.luau"));
    let vm = Vm::new("nui_demo", Limits::CLIENT, |_| {}).unwrap();
    vm.enable_nui_callbacks().unwrap();
    let events = Rc::new(RefCell::new(Vec::<Json>::new()));
    let trace = events.clone();
    vm.function("", "SendNUIMessage", move |_, v:Value| {trace.borrow_mut().push(sixm_script::nui::message(v)?); Ok(true)}).unwrap();
    vm.function("", "SetNuiFocus", |_, _: (bool,bool)| Ok(true)).unwrap();
    vm.function("", "SetNuiFocusKeepInput", |_, _: bool| Ok(true)).unwrap();
    for file in &bundle.scripts {vm.load(file, &bundle.files[file]).unwrap();}
    vm.command("nuidemo", 0, &[], "nuidemo").unwrap().unwrap();
    assert_eq!(events.borrow()[0]["action"], "open");
    let echoed=Rc::new(RefCell::new(None)); let reply=echoed.clone();
    vm.dispatch_nui("echo", &json!({"value":"Trai"}),move |answer| *reply.borrow_mut()=Some(answer.unwrap())).unwrap();
    assert_eq!(echoed.borrow().as_ref().unwrap(), &json!({"ok":true,"value":"Trai"}));
    vm.dispatch_nui("close",&Json::Null,|r|assert_eq!(r.unwrap()["ok"],true)).unwrap();
    assert_eq!(events.borrow().last().unwrap()["action"],"close");
}

/// A resource as FiveM's servers have them, in a folder of its own.
fn fivem_folder(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("sixm-fx-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("demo");
    for d in ["ui/img", "stream", "secret"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    for (path, text) in [
        (
            "fxmanifest.lua",
            r#"fx_version 'cerulean'
game 'gta5'
version '2.1'
shared_script 'config.lua'
client_scripts { 'client/*.lua', 'client.lua', '@other/lib.lua' }
server_scripts { 'server.lua' }
files { 'ui/**/*', 'locale.json', 'stream/car.yft', '*.lua' }
ui_page 'ui/index.html'
dependency 'other'"#,
        ),
        ("config.lua", "Config = { name = 'demo' }"),
        ("client.lua", "RegisterNetEvent('demo:hi', function(v) got = v end)"),
        (
            "server.lua",
            r#"RegisterNetEvent('demo:ask', function(a)
                local src = source
                SetResourceKvpInt('asked', GetResourceKvpInt('asked') + 1)
                Wait(10)
                TriggerClientEvent('demo:hi', src, { name = Config.name, a = a, times = GetResourceKvpInt('asked'), version = GetResourceMetadata(GetCurrentResourceName(), 'version') })
            end)
            RegisterCommand('demo', function(source, args) print('from ' .. source .. ' ' .. args[1]); SaveResourceFile(GetCurrentResourceName(), 'out.json', json.encode(args)) end)
            print(LoadResourceFile(GetCurrentResourceName(), '../../x'), LoadResourceFile(GetCurrentResourceName(), 'locale.json'), SaveResourceFile(GetCurrentResourceName(), 'server.lua', 'x'))
            function never() ESXGetThing() end"#,
        ),
        ("locale.json", "{}"),
        ("ui/index.html", "<p>hi</p>"),
    ] {
        std::fs::write(dir.join(path), text).unwrap();
    }
    std::fs::write(dir.join("ui/img/a.png"), [0x89u8, 0xff, 0, 1]).unwrap();
    std::fs::write(dir.join("stream/car.yft"), [0u8, 0xff, 0xfe]).unwrap();
    root
}

#[test]
fn a_fivem_folder_becomes_a_bundle_without_its_server_code() {
    let root = fivem_folder("bundle");
    let dir = root.join("demo");
    let (m, fx) = fivem::load(&dir, "fxmanifest.lua").unwrap();
    assert_eq!(m.client_scripts, ["config.lua", "client.lua"]);
    assert_eq!(m.server_scripts, ["config.lua", "server.lua"]);
    let b = client_bundle("demo", &dir, &m, Some(&fx)).unwrap();
    assert!(b.files.contains_key("locale.json") && b.files.contains_key("ui/img/a.png"));
    assert!(!b.files.contains_key("server.lua"), "{:?}", b.files.keys());
    let notes = fx.notes.join("\n");
    for n in ["@other/lib.lua", "client/*.lua", "stream/", "other: exports"] {
        assert!(notes.contains(n), "{n} in {notes}");
    }
    let (page, assets) = sixm_script::nui::unpack(&b.files, &b.scripts).unwrap().unwrap();
    assert_eq!((page.as_str(), assets["ui/img/a.png"].as_slice()), ("ui/index.html", &[0x89u8, 0xff, 0, 1][..]));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_fivem_resource_runs_on_the_server() {
    let root = fivem_folder("run");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let l = lines.clone();
    let r = Resources::start(&server, root.clone(), Admins::default(), move |line| l.lock().unwrap().push(line));
    let a = Client::connect(&server.addr.to_string(), "alice", Identity::generate().unwrap()).unwrap();
    wait(&a, 500);
    a.emit("demo:ask", vec![serde_json::json!(5)]);
    let e = wait(&a, 500);
    let got = e.iter().find_map(|e| match e {
        Event::Script { name, args } if name == "demo:hi" => Some(args[0].clone()),
        _ => None,
    });
    assert_eq!(got, Some(serde_json::json!({"name": "demo", "a": 5, "times": 1, "version": "2.1"})), "{e:?}");
    r.console("demo one two");
    let said = lines.lock().unwrap().join("\n");
    assert!(said.contains("from 0 one") && said.contains("nil {} false"), "{said}");
    assert!(said.contains("doesn't have: ESXGetThing"), "{said}");
    assert_eq!(std::fs::read_to_string(root.join("demo/out.json")).unwrap(), r#"["one","two"]"#);
    a.close();
    let _ = std::fs::remove_dir_all(root);
}

/// What a script stores when a player leaves is on the disk before a server
/// that stops has ended.
#[test]
fn a_stopping_server_keeps_what_player_left_stores() {
    let root = std::env::temp_dir().join(format!("sixm-goodbye-{}", std::process::id()));
    let dir = root.join("keeper");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("resource.toml"), "server_scripts = [\"server.luau\"]\n").unwrap();
    let script = "on(\"player_left\", function(p)\n\
        local till = os.clock() + 0.05\n\
        while os.clock() < till do end\n\
        store.set(\"last\", p.name)\nend)\n";
    std::fs::write(dir.join("server.luau"), script).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let mut server = rt.block_on(start(options, |_| {})).unwrap();
    let r = Resources::start(&server, root.clone(), Admins::default(), |l| eprintln!("{l}"));
    let a = Client::connect(&server.addr.to_string(), "alice", Identity::generate().unwrap()).unwrap();
    wait(&a, 500);
    assert!(a.joined());
    assert!(rt.block_on(server.goodbye()) && r.settle(Duration::from_secs(2)));
    assert!(crate::store::flush(Duration::from_secs(2)));
    let kept = std::fs::read_to_string(dir.join("store.json")).unwrap();
    assert!(kept.contains("alice"), "{kept}");
    a.close();
    let _ = std::fs::remove_dir_all(root);
}

/// `examples/fivem_port`, as the porting guide has it: the script as FiveM
/// has it, ported with the bridge, and written anew.
#[test]
fn the_porting_guides_examples_run() {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
    let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    for version in ["original", "quick_port", "full_port"] {
        let root = std::env::temp_dir().join(format!("sixm-port-{version}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        copy(&examples.join("fivem_port").join(version), &root.join("meetup"));
        copy(&examples.join("sixm_bridge"), &root.join("sixm_bridge"));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
        let server = rt.block_on(start(options, |_| {})).unwrap();
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let l = lines.clone();
        let owner = Identity::generate().unwrap();
        let admins = Admins::default();
        admins.write().unwrap().insert(owner.public_hex());
        let _r = Resources::start(&server, root.clone(), admins, move |line| l.lock().unwrap().push(line));
        let a = Client::connect(&server.addr.to_string(), "alice", owner).unwrap();
        let b = Client::connect(&server.addr.to_string(), "bob", Identity::generate().unwrap()).unwrap();
        wait(&a, 400);
        for (c, x) in [(&a, 10.0), (&b, 300.0)] {
            c.send_state(PlayerState { seq: 1, pos: [x, 20.0, 30.0], ..PlayerState::default() });
        }
        wait(&a, 300);
        let log = || lines.lock().unwrap().join("\n");
        assert!(log().contains("meetup 1.0 started") && !log().contains("doesn't have"), "{version}: {}", log());

        let heard = |e: &[Event], text: &str| said(e).iter().any(|(_, _, t)| t.contains(text));
        b.command("meet");
        assert!(heard(&wait(&b, 400), "No meet is set yet."), "{version}");
        // Admins only.
        b.command("setmeet");
        assert!(!heard(&wait(&b, 400), "The meet has moved."), "{version}");
        a.command("setmeet");
        assert!(heard(&wait(&b, 400), "The meet has moved."), "{version}: {}", log());

        b.command("meet");
        let e = wait(&b, 400);
        let go = |wanted: &str, e: &[Event]| e.iter().find_map(|e| match e {
            Event::Script { name, args } if name == wanted => Some(args.clone()),
            _ => None,
        });
        match version {
            "quick_port" => assert_eq!(go("sixm_bridge:teleport", &e).map(|a| a.iter().filter_map(Json::as_f64).collect::<Vec<_>>()), Some(vec![10.0, 20.0, 30.0]), "{e:?}"),
            _ => assert_eq!(go("meetup:go", &e).map(|a| (a[0]["x"].as_f64(), a[0]["z"].as_f64())), Some((Some(10.0), Some(30.0))), "{e:?}"),
        }
        b.command("meetcar");
        let e = wait(&b, 400);
        let cars = e.iter().filter(|e| matches!(e, Event::Object(_))).count();
        // The script as it was asks the game for the car, which has no such function yet.
        assert_eq!(cars, usize::from(version != "original"), "{version}: {e:?} {}", log());
        assert!(!log().contains("error"), "{version}: {}", log());
        a.close();
        b.close();
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn equipment_grants_are_local_to_one_recipient_and_limited() {
    for (policy, granted) in [("admins", false), ("everyone", true), ("nobody", false), ("bad", false)] {
        let vm = Vm::new("weapons", Limits::SERVER, |_| {}).unwrap();
        vm.set("weapon_list", "pistol 362c337e\nspistol 362c337e\n").unwrap();
        vm.load("fixture", r#"
            clock, count, admin = 0, 0, false
            function now() return clock end
            function is_admin(id) return admin end
            function player(id) return if id == 7 then {pos={}} else nil end
            function net.emit(id, event, key)
                assert(id == 7)
                if event == "weapons:apply" then
                    assert(key == "362c337e")
                    count += 1
                end
            end
        "#).unwrap();
        let src = include_str!("../../resources/weapons/server.luau")
            .replace("local access = \"admins\"", &format!("local access = \"{policy}\""));
        vm.load("server.luau", &src).unwrap();
        let run = |query: &str| {
            vm.load("advance", "clock += 3").unwrap();
            vm.command("weapon", 7, &[query.to_owned()], "").unwrap().unwrap();
        };
        run("pis");
        run(".*");
        run("");
        assert!(vm.fire_net("weapons:script", Some(7), &[json!(7), json!("pistol")]).is_empty());
        assert!(vm.fire_net("weapons:pick", Some(7), &[json!("pistol"), json!(8)]).is_empty());
        assert_eq!(vm.eval("return count").unwrap(), json!(0));
        run("PISTOL");
        assert!(vm.fire("weapons:script", &[json!(7), json!("pistol")]).is_empty());
        assert_eq!(vm.eval("return count").unwrap(), json!(u8::from(granted)));
        vm.load("admin", "admin = true; clock += 3").unwrap();
        assert!(vm.fire("weapons:script", &[json!(7), json!("spis")]).is_empty());
        let extra = u8::from(policy == "admins" || granted);
        assert_eq!(vm.eval("return count").unwrap(), json!(u8::from(granted) + extra));
    }
}

#[test]
fn equipment_polls_once_and_older_clients_do_not_need_the_bridge() {
    let vm = Vm::new("weapons", Limits::CLIENT, |_| {}).unwrap();
    vm.load("fixture", "ui = { notify = function(text) notice = text end }; starts, polls = 0, 0").unwrap();
    vm.load("client.luau", include_str!("../../resources/weapons/client.luau")).unwrap();
    let receive = || assert!(vm.fire_net("weapons:apply", None, &[json!("362c337e")]).is_empty());
    receive();
    vm.load("bridge", r#"
        function weapon_step(key)
            if key then starts += 1; return "waiting" end
            polls += 1
            return "done"
        end
    "#).unwrap();
    receive();
    assert!(vm.fire_net("weapons:apply", None, &[json!("ccca787d")]).is_empty());
    assert_eq!(vm.eval("return notice").unwrap(), json!("Still waiting for your last choice. Try again when it finishes."));
    for _ in 0..3 { assert!(vm.fire("tick", &[]).is_empty()); }
    assert_eq!(vm.eval("return {starts, polls}").unwrap(), json!([1, 1]));
}

#[test]
fn equipment_categories_are_navigation_not_grants() {
    let vm = Vm::new("weapons", Limits::SERVER, |_| {}).unwrap();
    vm.set("weapon_list", include_str!("../../resources/weapons/weapons.txt")).unwrap();
    vm.load("fixture", r#"
        clock, grants = 0, 0
        function now() return clock end
        function is_admin(id) return id == 7 end
        function player(id) return {pos={}} end
        function net.emit(id, event, data, restricted)
            assert(id == 7)
            if event == "weapons:apply" then
                assert(data == "ccca787d")
                grants += 1
            elseif event == "weapons:page" then
                assert(restricted and table.find(data.tools, "fishing-rod"))
                assert(not table.find(data.tools, "camera"))
            else
                assert(event == "chat:add")
            end
        end
    "#).unwrap();
    vm.load("server.luau", include_str!("../../resources/weapons/server.luau")).unwrap();
    assert!(vm.fire_net("weapons:list", Some(7), &[]).is_empty());
    for query in ["", "tools", "camera", "grenade", "ccca787d", "fishing-rod"] {
        vm.load("advance", "clock += 3").unwrap();
        vm.command("weapon", 7, &[query.to_owned()], "").unwrap().unwrap();
    }
    vm.load("advance", "clock += 2").unwrap();
    assert!(vm.fire_net("weapons:pick", Some(7), &[json!("fishing-rod")]).is_empty());
    assert_eq!(vm.eval("return grants").unwrap(), json!(1));
}

/// Waits until `ok`, 10 s at most.
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `/time` and `/weather`: an admin's change reaches every player, another
/// player's is refused, and a wrong value changes nothing.
#[test]
fn admins_set_the_time_and_weather() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    server.set_world(|w| w.ms_per_minute = 0);
    let boss = Identity::generate().unwrap();
    let admins = Admins::default();
    admins.write().unwrap().insert(boss.public_hex());
    let resources = Resources::start(&server, shipped(), admins, |_| {});
    let addr = server.addr.to_string();
    let a = Client::connect(&addr, "alice", boss).unwrap();
    let b = Client::connect(&addr, "bob", Identity::generate().unwrap()).unwrap();
    until("both in", || server.players().len() == 2);
    // Types a line and waits for the server's answer with `part` in it.
    let says = |c: &Client, line: &str, part: &str| {
        c.command(line);
        until(&format!("`{part}` after /{line}"), || c.events().iter().any(|e| matches!(e, Event::Notice(t) if t.contains(part))));
    };
    let clock = || { let w = server.world(); (w.hour, w.minute, w.ms_per_minute) };
    let seen = |h, m| until("bob sees the time", || b.view().world_now().is_some_and(|w| (w.hour, w.minute) == (h, m)));
    let seen_weather = |name| until("bob sees the weather", || b.view().world_now().is_some_and(|w| w.weather == crate::joaat(name)));

    says(&b, "time 03:00", "admin");
    says(&b, "weather thunder now", "admin");
    assert_eq!((clock(), server.world().weather), ((12, 0, 0), 0));

    says(&a, "time 21:30", "21:30");
    assert_eq!(clock(), (21, 30, 0));
    seen(21, 30);
    says(&a, "time 25:00", "didn't work");
    assert_eq!(clock(), (21, 30, 0));

    // Run starts a stopped clock, and leaves a running one's pace alone.
    says(&a, "time run", "now.");
    assert_eq!(clock().2, 2000);
    server.set_world(|w| w.ms_per_minute = 5000);
    says(&a, "time run", "now.");
    assert_eq!(clock().2, 5000);
    says(&a, "time freeze", "stopped");
    assert_eq!(clock().2, 0);
    says(&a, "time run", "now.");
    assert_eq!(clock().2, 5000, "back to the pace before the freeze");

    says(&a, "weather Rain now", "Weather: rain.");
    assert_eq!(server.world().weather, crate::joaat("rain"));
    seen_weather("rain");
    says(&a, "weather snowstorm", "no weather");
    assert_eq!(server.world().weather, crate::joaat("rain"), "a wrong name changes nothing");
    says(&a, "weather fog", "Weather: fog");
    says(&a, "weather clear", "Next weather");
    assert_eq!(server.world().weather, crate::joaat("fog"), "a blend is not cut short");
    // The server's beat leaves the waiting one alone while the blend runs.
    assert!(crate::weather::beat(&server.handle()).is_none());
    assert_eq!(server.world().weather, crate::joaat("fog"));
    // And a newer one replaces it.
    says(&a, "weather rain now", "Weather: rain.");
    assert!(crate::weather::beat(&server.handle()).is_none());
    assert_eq!(server.world().weather, crate::joaat("rain"));
    drop((a, b, resources, server));
}

/// Admins' tags in chat: on an admin's lines only, as `[admin_tag]` sets
/// them; each admin changes their own with /tag, kept by their key through a
/// restart; and a server with tags off has none to change.
#[test]
fn admins_lines_carry_their_tag_and_each_admin_sets_their_own() {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            if e.path().is_dir() {
                copy(&e.path(), &to.join(e.file_name()))
            } else {
                std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
            }
        }
    }
    let root = std::env::temp_dir().join(format!("sixm-admin-tags-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    copy(
        &shipped().join("chat"),
        &root.join("resources").join("chat"),
    );
    let dir = root.join("resources");
    let boss = Identity::generate().unwrap().pkcs8().to_vec();
    let bo_key = Identity::generate().unwrap().pkcs8().to_vec();
    let bo_hex = Identity::from_pkcs8(&bo_key).unwrap().public_hex();
    let admins = Admins::default();
    let rt = tokio::runtime::Runtime::new().unwrap();
    // A server with its chat, an admin (boss) and a player in: (server, resources, boss, player).
    let run = |tag: crate::config::AdminTag| {
        let options = ServerOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            max_players: 8,
            ..Default::default()
        };
        let server = rt.block_on(start(options, |_| {})).unwrap();
        let id = Identity::from_pkcs8(&boss).unwrap();
        admins.write().unwrap().insert(id.public_hex());
        let db = crate::database::Engine::new(root.join("data"), Default::default());
        let resources =
            Resources::configured(db, &server, dir.clone(), admins.clone(), tag, |_| {});
        let addr = server.addr.to_string();
        let a = Client::connect(&addr, "Ann", id).unwrap();
        let b = Client::connect(&addr, "Bo", Identity::from_pkcs8(&bo_key).unwrap()).unwrap();
        until("both in", || server.players().len() == 2);
        // The admin's /tag, with Tab's values for each of its words.
        let joined = wait(&a, 300);
        let listed = joined.iter().find_map(|e| match e {
            Event::Script { name, args } if name == "chat:suggestions" => {
                args[0].as_array().cloned()
            }
            _ => None,
        });
        let tag = listed
            .unwrap_or_default()
            .into_iter()
            .find(|c| c["name"] == "tag")
            .expect("/tag listed");
        assert!(
            tag["after"]["colour"]
                .as_array()
                .is_some_and(|c| c.contains(&json!("red"))),
            "{tag}"
        );
        assert_eq!(tag["after"]["bold"], json!(["on", "off"]));
        assert_eq!(tag["after"]["text"], json!(null));
        wait(&b, 300);
        (server, resources, a, b)
    };
    // The first `chat:add` `c` gets after `send` that `ok` takes: (text, tag).
    let next = |c: &Client, send: &dyn Fn(), ok: &dyn Fn(&serde_json::Value) -> bool| {
        wait(c, 100);
        send();
        let mut got = None;
        until("a chat line", || {
            got = c.events().into_iter().find_map(|e| match e {
                Event::Script { name, mut args } if name == "chat:add" && ok(&args[0]) => {
                    Some(args.remove(0))
                }
                _ => None,
            });
            got.is_some()
        });
        let m = got.unwrap();
        (
            m["text"].as_str().unwrap_or("").to_owned(),
            m["tag"].clone(),
        )
    };
    let says = |from: &Client, to: &Client, text: &str| {
        next(to, &|| from.emit("chat:message", vec![json!(text)]), &|m| {
            m["text"] == text
        })
        .1
    };
    let tag = |from: &Client, line: &str| {
        next(from, &|| from.command(line), &|m| m["kind"] == "system").0
    };
    let red = json!({"text": "[Admin]", "color": [230, 60, 60], "bold": false});

    let (server, resources, a, b) = run(Default::default());
    assert_eq!(says(&a, &b, "hi"), red, "the admin's line");
    assert_eq!(says(&b, &a, "hey"), json!(null), "a player's line has none");
    assert_eq!(
        next(&b, &|| a.command("me waves"), &|m| m["kind"] == "me").1,
        red
    );
    assert!(
        tag(&a, "tag").starts_with("Your tag: [Admin], red."),
        "{}",
        tag(&a, "tag")
    );
    assert!(tag(&a, "tag text Dev Team").contains("[Dev Team]"));
    assert!(tag(&a, "tag colour #3080FF").contains("#3080ff"));
    assert!(tag(&a, "tag bold on").ends_with("bold."));
    assert!(
        tag(&a, "tag text ABCDEFGHIJKLMNOPQ").contains("1 to 16"),
        "too long changes nothing"
    );
    assert!(tag(&a, "tag colour crimson").contains("#rrggbb"));
    let dev = json!({"text": "[Dev Team]", "color": [0x30, 0x80, 0xff], "bold": true});
    assert_eq!(says(&a, &b, "hi"), dev);
    // A player has no tag to change: the server refuses before the chat sees it.
    b.command("tag off");
    until("bo refused", || {
        b.events()
            .iter()
            .any(|e| matches!(e, Event::Notice(t) if t.contains("only an admin")))
    });
    assert_eq!(says(&a, &b, "hi"), dev);
    drop((a, b, resources, server));

    // Kept by the admin's key, past a restart.
    let (server, resources, a, b) = run(Default::default());
    assert_eq!(says(&a, &b, "back"), dev);
    // Every game is told the admins' tags, for nameplates, when they change.
    let tags = |c: &Client, ok: &dyn Fn(&serde_json::Value) -> bool| {
        until("the tags", || {
            c.events().iter().any(|e| matches!(e, Event::Script { name, args } if name == "chat:tags" && ok(&args[0])))
        })
    };
    let none = |v: &serde_json::Value| {
        v.as_array().is_some_and(|a| a.is_empty()) || v.as_object().is_some_and(|o| o.is_empty())
    };
    assert!(tag(&a, "tag off").contains("off"));
    tags(&b, &none);
    // Hidden, a change still says what it keeps.
    assert_eq!(
        tag(&a, "tag bold on"),
        "Your tag is off: [Dev Team], #3080ff, bold (/tag on shows it)."
    );
    assert_eq!(says(&a, &b, "hidden"), json!(null));
    assert!(tag(&a, "tag on").contains("[Dev Team]"));
    let ann = server
        .players()
        .into_iter()
        .find(|p| p.name == "Ann")
        .unwrap()
        .id;
    let listed = json!([{"id": ann, "name": "Ann", "text": "[Dev Team]", "color": [0x30, 0x80, 0xff], "bold": true}]);
    tags(&b, &|v| *v == listed);
    assert!(tag(&a, "tag reset").starts_with("Your tag: [Admin], red."));
    assert_eq!(says(&a, &b, "plain"), red);
    assert!(tag(&a, "tag colour blue").contains("blue"));
    // An admin changes another admin's tag by their #id; a player has none.
    let bo = server
        .players()
        .into_iter()
        .find(|p| p.name == "Bo")
        .unwrap()
        .id;
    assert!(tag(&a, &format!("tag #{bo} text Bot")).contains("isn't an admin"));
    assert!(tag(&a, "tag #99 off").contains("nobody is #99"));
    admins.write().unwrap().insert(bo_hex.clone());
    let told = next(&b, &|| a.command(&format!("tag #{bo} text Bot")), &|m| {
        m["text"]
            .as_str()
            .is_some_and(|t| t.contains("changed your tag"))
    });
    assert_eq!(told.0, "Ann changed your tag. Your tag: [Bot], red.");
    assert_eq!(
        says(&b, &a, "beep"),
        json!({"text": "[Bot]", "color": [230, 60, 60], "bold": false})
    );
    assert!(tag(&a, &format!("tag #{bo} colour green")).starts_with("Bo's tag: [Bot], green."));
    assert!(tag(&a, &format!("tag #{bo} brackets off")).contains("every admin's"));
    assert!(
        tag(&a, "tag").starts_with("Your tag: [Admin], blue."),
        "Ann's own kept"
    );
    assert!(tag(&a, &format!("tag #{bo} reset")).starts_with("Bo's tag: [Admin], red."));
    admins.write().unwrap().remove(&bo_hex);
    drop((a, b, resources, server));

    // server.toml's own look, and tags off.
    let set = crate::config::AdminTag {
        text: "Staff".into(),
        brackets: false,
        bold: true,
        ..Default::default()
    };
    let (server, resources, a, b) = run(set);
    assert_eq!(
        says(&a, &b, "hi"),
        json!({"text": "Staff", "color": [80, 150, 255], "bold": true}),
        "the admin's colour over the server's look"
    );
    // Brackets are every admin's: kept in the store over server.toml's.
    let blue = |text: &str| json!({"text": text, "color": [80, 150, 255], "bold": true});
    assert!(tag(&a, "tag brackets on").contains("Brackets on every admin's tag: on."));
    assert_eq!(says(&a, &b, "hi"), blue("[Staff]"));
    assert!(tag(&a, "tag brackets maybe").contains("on|off|default"));
    // A word said is kept, though it was server.toml's then.
    assert!(tag(&a, "tag text Staff").contains("[Staff]"));
    drop((a, b, resources, server));
    let (server, resources, a, b) = run(crate::config::AdminTag {
        bold: true,
        ..Default::default()
    });
    assert_eq!(says(&a, &b, "kept"), blue("[Staff]"));
    assert!(tag(&a, "tag text Admin").contains("[Admin]"));
    assert!(tag(&a, "tag brackets off").contains(": off."));
    assert_eq!(says(&a, &b, "hi"), blue("Admin"));
    assert!(
        tag(&a, "tag brackets default").contains(": on."),
        "server.toml's again"
    );
    assert_eq!(says(&a, &b, "hi"), blue("[Admin]"));
    drop((a, b, resources, server));
    let (server, resources, a, b) = run(crate::config::AdminTag {
        enabled: false,
        ..Default::default()
    });
    assert_eq!(says(&a, &b, "hi"), json!(null));
    assert!(tag(&a, "tag text Dev").contains("off on this server"));
    drop((a, b, resources, server));
    let _ = std::fs::remove_dir_all(root);
}

/// Changing the world often must not hold its clock up.
#[test]
fn the_clock_runs_on_through_many_changes() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    // A game second every 83 ms, a change about every 20.
    let first = server.set_world(|w| w.ms_per_minute = 5000).day_seconds();
    let from = Instant::now();
    while from.elapsed() < Duration::from_secs(2) {
        server.set_world(|w| w.ambient = !w.ambient);
        std::thread::sleep(Duration::from_millis(20));
    }
    let ran = server.world().day_seconds() - first;
    let real = from.elapsed().as_millis() as u32 * 60 / 5000;
    assert!(ran.abs_diff(real) <= 2, "{ran} game seconds, {real} expected");
}

#[test]
fn reconnect_and_chat_restart_keep_scenes_private_and_allow_exit() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(start(ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), ..Default::default() }, |_| {})).unwrap();
    let resources = Resources::start(&server, shipped(), Admins::default(), |_| {});
    let addr = server.addr.to_string();
    let key = Identity::generate().unwrap();
    let join = || {
        let c = Client::connect(&addr, "scene", Identity::from_pkcs8(key.pkcs8()).unwrap()).unwrap();
        until("joined", || c.view().id.is_some());
        c
    };
    let a = join();
    let id = a.view().id.unwrap();
    let zone = |n| until("expected zone", || server.zone(id) == Some(n));
    let scene = |c: &Client| {
        c.emit("sixm:mode", vec![json!(true)]);
        zone(1);
        c.emit("sixm:scene", vec![json!(true)]);
        zone(1000 + id);
    };
    scene(&a);
    let b = Client::connect(&addr, "second", Identity::generate().unwrap()).unwrap();
    until("second joined", || b.view().id.is_some());
    let other = b.view().id.unwrap();
    assert_ne!(id, other);
    assert_eq!(server.zone(other), Some(0));
    b.emit("sixm:mode", vec![json!(true)]);
    b.emit("sixm:scene", vec![json!(true)]);
    until("two separate scenes", || server.zone(other) == Some(1000 + other));
    a.close_for_now();
    let mut a = join();
    zone(1000 + id);
    a.emit("sixm:mode", vec![json!(true)]);
    a.command("players");
    until("mode processed", || said(&a.events()).iter().any(|m| m.2.contains(" in: ")));
    zone(1000 + id);
    a.emit("sixm:scene", vec![json!(true)]);
    zone(1000 + id);
    a.emit("sixm:mode", vec![json!(false)]);
    zone(0);
    for story in [false, true] {
        scene(&a);
        a.close();
        until("really left", || server.zone(id).is_none());
        a = join();
        assert_eq!(a.view().id, Some(id));
        zone(0);
        if story {
            scene(&a);
            assert!(resources.console("restart chat").contains("restarted"));
            a.emit("sixm:scene", vec![json!(false)]);
            zone(1);
        } else {
            a.emit("sixm:mode", vec![json!(false)]);
            zone(0);
        }
    }
    assert_eq!(server.zone(other), Some(1000 + other));
}

#[test]
fn only_admins_move_players_and_respect_the_targets_mode() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(start(ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), ..Default::default() }, |_| {})).unwrap();
    let boss = Identity::generate().unwrap();
    let admins = Admins::default();
    admins.write().unwrap().insert(boss.public_hex());
    let resources = Resources::start(&server, shipped(), admins, |_| {});
    let addr = server.addr.to_string();
    let a = Client::connect(&addr, "admin", boss).unwrap();
    let b = Client::connect(&addr, "player", Identity::generate().unwrap()).unwrap();
    until("suggestions without zone", || b.events().iter().any(|e| matches!(e,
        Event::Script { name, args } if name == "chat:suggestions"
            && args[0].as_array().unwrap().iter().all(|s| s["name"] != "zone"))));
    // An admin's include the admins' own, with how to type them.
    until("an admin's suggestions with zone and time", || a.events().iter().any(|e| matches!(e,
        Event::Script { name, args } if name == "chat:suggestions"
            && args[0].as_array().unwrap().iter().any(|s| s["name"] == "zone")
            && args[0].as_array().unwrap().iter().any(|s| s["name"] == "time" && s["usage"].as_str().is_some_and(|u| u.starts_with("/time"))))));
    let id = b.view().id.unwrap();
    b.command("zone 5");
    until("admin only", || b.events().iter().any(|e| matches!(e, Event::Notice(t) if t.contains("admin"))));
    let command = |args: &str, reply: &str| {
        a.command(&format!("zone {args}"));
        until(reply, || said(&a.events()).iter().any(|m| m.2.contains(reply)));
    };
    command("7", "you are in zone 7");
    command("#bad 0", "player number");
    command("#99999 0", "no player");
    command(&format!("#{id} 1000"), "0 to 999");
    command(&format!("#{id} 1e2"), "0 to 999");
    command(&format!("#{id} 1"), "is for story mode");
    assert_eq!(server.zone(id), Some(0));
    command(&format!("#{id} 8"), "is in zone 8");
    command(&format!("#{id} 0"), "is in zone 0");
    b.emit("sixm:mode", vec![json!(true)]);
    b.emit("sixm:scene", vec![json!(true)]);
    until("private scene", || server.zone(id) == Some(1000 + id));
    assert!(resources.console("restart chat").contains("restarted"));
    command(&format!("#{id} 0"), "story mode stays");
    command(&format!("#{id} 1"), "is in zone 1");
    assert_eq!(server.zone(id), Some(1));
    assert_eq!(server.zone(a.view().id.unwrap()), Some(7));
    let grid = 0x5243_0001;
    assert!(server.handle().set_zone(id, grid));
    b.emit("sixm:mode", vec![json!(true)]);
    b.command("players");
    until("still on the grid", || said(&b.events()).iter().any(|m| m.2.contains(" in: ")));
    assert_eq!(server.zone(id), Some(grid));
    assert!(resources.console("restart chat").contains("restarted"));
    command(&format!("#{id} 0"), "mode unknown");
    assert_eq!(server.zone(id), Some(grid));
}

/// Two story players lose their connection in a cutscene and come back while
/// their places are held. One's cutscene still runs: they are never among the
/// others, not for a moment. The other's ended meanwhile, which their game
/// never says: they are back with the others by themselves. And the wait for
/// that word undoes nothing that happens to other players during it.
#[test]
fn a_lost_connection_neither_exposes_a_running_scene_nor_keeps_an_ended_one() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = lines.clone();
    let server = rt
        .block_on(start(ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), ..Default::default() }, move |l| {
            log.lock().unwrap().push(l.to_string())
        }))
        .unwrap();
    let resources = Resources::start(&server, shipped(), Admins::default(), |_| {});
    let addr = server.addr.to_string();
    let join = |key: &Identity| {
        let c = Client::connect(&addr, "scene", Identity::from_pkcs8(key.pkcs8()).unwrap()).unwrap();
        until("joined", || c.view().id.is_some());
        c
    };
    let into_scene = |key: &Identity| {
        let c = join(key);
        let id = c.view().id.unwrap();
        c.emit("sixm:mode", vec![json!(true)]);
        c.emit("sixm:scene", vec![json!(true)]);
        until("alone", || server.zone(id) == Some(1000 + id));
        (c, id)
    };
    let (running, ended) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (a, on) = into_scene(&running);
    let (b, over) = into_scene(&ended);
    // Five more who come back in the same way, each to something else.
    let keys: Vec<Identity> = (0..5).map(|_| Identity::generate().unwrap()).collect();
    let more: Vec<(Client, u32)> = keys.iter().map(into_scene).collect();
    let ids: Vec<u32> = more.iter().map(|m| m.1).collect();
    a.close_for_now();
    b.close_for_now();
    more.into_iter().for_each(|(c, _)| c.close_for_now());
    let seen = lines.lock().unwrap().len();
    let (a, b) = (join(&running), join(&ended));
    let mut more: Vec<Client> = keys.iter().map(join).collect();
    a.emit("sixm:mode", vec![json!(true)]);
    b.emit("sixm:mode", vec![json!(true)]);
    for c in &more {
        c.emit("sixm:mode", vec![json!(true)]);
        c.command("players");
    }
    for c in &more {
        until("waiting", || said(&c.events()).iter().any(|m| m.2.contains(" in: ")));
    }
    let grid = 0x5243_0001;
    // 0 goes to free roam, 1 is put on a race's grid, 2 is moved by an admin.
    more[0].emit("sixm:mode", vec![json!(false)]);
    until("free roam at once", || server.zone(ids[0]) == Some(0));
    assert!(server.handle().set_zone(ids[1], grid));
    resources.console(&format!("zone #{} 1", ids[2]));
    until("moved by an admin", || server.zone(ids[2]) == Some(1));
    // 3 leaves for good and is in a new cutscene; 4 is lost and back again.
    more.remove(3).close();
    until("left", || server.zone(ids[3]).is_none());
    let (again, same) = into_scene(&keys[3]);
    assert_eq!(same, ids[3]);
    more.remove(3).close_for_now();
    let back = join(&keys[4]);
    back.emit("sixm:mode", vec![json!(true)]);
    back.emit("sixm:scene", vec![json!(true)]);
    // The game sees its cutscene a little later.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(server.zone(on), Some(1000 + on));
    a.emit("sixm:scene", vec![json!(true)]);
    let end = Instant::now() + Duration::from_secs(20);
    while server.zone(over) != Some(1) {
        assert!(Instant::now() < end, "still alone after a cutscene that is over");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Well past the wait: a cutscene that runs is never cut short.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(server.zone(on), Some(1000 + on));
    let want = [0, grid, 1, 1000 + ids[3], 1000 + ids[4]];
    assert_eq!(ids.iter().map(|&i| server.zone(i).unwrap()).collect::<Vec<_>>(), want);
    for id in [on, ids[4]] {
        let moved = format!("#{id} is in zone");
        assert!(!lines.lock().unwrap()[seen..].iter().any(|l| l.contains(&moved)), "moved during a cutscene");
    }
    drop((again, back, more));
    a.emit("sixm:scene", vec![json!(false)]);
    until("the cutscene is over", || server.zone(on) == Some(1));
}

/// `set_car_looks` and `car_looks` from a resource: what a script sets is
/// what everyone is told, and every refusal says why.
#[test]
fn a_resource_sets_a_cars_looks_and_reads_them_back() {
    let root = std::env::temp_dir().join(format!("sixm-looks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("looks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("resource.toml"),
        "version = \"1.0\"\nserver_scripts = [\"server.luau\"]\n",
    )
    .unwrap();
    std::fs::write(dir.join("server.luau"), r#"
        register_command("paint", function(src, args)
            local looks = { kit = "5", parts = { { "fdb508cb", "c3a1" }, { "0x8cb81681", "2002" } }, dirt = 0.5 }
            local how = args[2]
            if how == "hash" then looks.parts[1][2] = "zz"
            elseif how == "long" then looks.kit = "123456789"
            elseif how == "dirt" then looks.dirt = 2
            elseif how == "typo" then looks.part, looks.parts = looks.parts, nil
            elseif how == "shape" then looks = 3
            elseif how == "twice" then looks.parts[2][2] = "c3a1"
            elseif how == "slots" then looks.parts[2][1] = "fdb508cb"
            elseif how == "nokit" then looks.kit = nil
            elseif how == "zerokit" then looks.kit = "0"
            elseif how == "preset" then looks.preset = "9"
            elseif how == "empty" then looks = {}
            elseif how == "many" then
                looks.parts = {}
                for i = 1, 65 do looks.parts[i] = { string.format("%x", i), string.format("%x", i) } end
            end
            print("paint", set_car_looks(tonumber(args[1]), looks))
        end)
        register_command("readback", function(src, args)
            local l = car_looks(tonumber(args[1]))
            if not l then return print("readback none") end
            print("readback", l.kit, #l.parts, l.parts[1][1], l.parts[1][2], l.parts[2][1], l.parts[2][2], string.format("%.2f", l.dirt))
        end)
    "#).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions {
        bind: "127.0.0.1:0".parse().unwrap(),
        max_players: 8,
        ..Default::default()
    };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let l = lines.clone();
    let r = Resources::start(&server, root.clone(), Admins::default(), move |line| {
        l.lock().unwrap().push(line)
    });
    let a = Client::connect(
        &server.addr.to_string(),
        "painter",
        Identity::generate().unwrap(),
    )
    .unwrap();
    until("joined", || a.view().id.is_some());
    a.spawn_object(larp_net::ObjectKind::Vehicle, 0x3d45, [0.0; 3], 0.0);
    until("a car", || !server.objects().is_empty());
    let car = server.objects()[0].id;
    let say = |line: String| {
        lines.lock().unwrap().clear();
        r.console(&line);
        let said = lines.lock().unwrap().join("\n");
        said
    };

    assert!(say(format!("readback {car}")).contains("readback none"));
    assert!(say(format!("paint {car}")).contains("paint true"));
    // Hashes come back as hex, paint first, dirt as the number it was.
    let back = say(format!("readback {car}"));
    assert!(
        back.contains("readback 5 2 fdb508cb c3a1 8cb81681 2002 0.50"),
        "{back}"
    );
    until("the owner is told", || {
        a.view()
            .objects
            .get(&car)
            .and_then(|o| o.looks.as_ref())
            .is_some_and(|l| l.kit == 5)
    });
    // What they hand back is what they were given: an equal set is no revision.
    assert!(say(format!("paint {car}")).contains("paint true"));
    assert_eq!(server.handle().car_looks(car).map(|l| l.version), Some(1));

    for (how, why) in [
        ("hash", "a hash is not up to 8 hex digits"),
        ("long", "a hash is not up to 8 hex digits"),
        ("dirt", "dirt is a number from 0 to 1"),
        ("typo", "give {kit, parts"),
        ("shape", "give {kit, parts"),
        ("preset", "give {kit, parts"),
        ("twice", "an item is listed twice"),
        ("slots", "a slot is listed twice"),
        ("nokit", "a kit is needed"),
        ("zerokit", "a kit is needed"),
        ("empty", "a kit is needed"),
        ("many", "too many parts"),
    ] {
        let said = say(format!("paint {car} {how}"));
        assert!(
            said.contains("paint false") && said.contains(why),
            "{how}: {said}"
        );
    }
    let said = say("paint 9999".into());
    assert!(
        said.contains("paint false") && said.contains("no such object"),
        "{said}"
    );
    assert_eq!(
        server.handle().car_looks(car).map(|l| l.version),
        Some(1),
        "no refusal changed the car"
    );
    a.close();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn local_status_json_reports_roster_and_resource_state() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let admins = crate::Admins { keys: Admins::default(), file: "admins.txt".into() };
    let host = Resources::start(&server, shipped(), admins.keys.clone(), |_| {});
    let players = || {
        let line = crate::admin(&server, &admins, "players --json").unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    assert_eq!(players(), serde_json::json!({"sixm_status": 1, "players": []}));
    let client = Client::connect(&server.addr.to_string(), "river", Identity::generate().unwrap()).unwrap();
    let _ = wait(&client, 350);
    let status = players();
    let row = &status["players"][0];
    assert_eq!(row["name"], "river");
    assert_eq!(row["key"].as_str().unwrap().len(), 8);
    assert_eq!(row.as_object().unwrap().len(), 3);
    let chat = || {
        let line = host.console("resources --json");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["sixm_status"], 1);
        value["resources"].as_array().unwrap().iter().find(|r| r["name"] == "chat").unwrap().clone()
    };
    assert_eq!(chat()["running"], true);
    assert!(chat()["kib"].is_number());
    host.console("stop chat");
    assert_eq!(chat()["running"], false);
    assert!(chat()["kib"].is_null());
    assert!(host.console("resources").contains("chat: stopped"));
}

/// A resource hears `player_died` and `player_respawned` with the documented
/// fields: the killer only when the game named another player who is in.
#[test]
fn resources_hear_deaths_and_respawns() {
    let root = std::env::temp_dir().join(format!("sixm-deaths-{}", std::process::id()));
    let dir = root.join("graves");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("resource.toml"), "server_scripts = [\"server.luau\"]\n").unwrap();
    let script = "on(\"player_died\", function(p, d)\n\
        net.emit(-1, \"graves:died\", {id = p.id, name = p.name, killer = d.killer, weapon = d.weapon})\nend)\n\
        on(\"player_respawned\", function(p)\n\
        net.emit(-1, \"graves:back\", {id = p.id, name = p.name})\nend)\n";
    std::fs::write(dir.join("server.luau"), script).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let _r = Resources::start(&server, root.clone(), Admins::default(), |l| eprintln!("{l}"));
    let addr = server.addr.to_string();
    let a = Client::connect(&addr, "alice", Identity::generate().unwrap()).unwrap();
    let b = Client::connect(&addr, "bob", Identity::generate().unwrap()).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while (a.view().players.len() < 1 || b.view().id.is_none()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let (ia, ib) = (a.view().id.unwrap(), b.view().id.unwrap());
    // The next script event called `name` that `a` hears (or 10 s).
    let next = |name: &str| {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            let found = a.events().into_iter().find_map(|e| match e {
                Event::Script { name: n, args } if n == name => Some(args[0].clone()),
                _ => None,
            });
            if found.is_some() {
                return found;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    };
    b.died(Some(ia), 7);
    assert_eq!(next("graves:died"), Some(json!({"id": ib, "name": "bob", "killer": ia, "weapon": 7})));
    b.respawned();
    assert_eq!(next("graves:back"), Some(json!({"id": ib, "name": "bob"})));
    // Nobody named, themselves, or someone who isn't here: no killer.
    for who in [None, Some(ib), Some(999)] {
        b.died(who, 0);
        assert_eq!(next("graves:died"), Some(json!({"id": ib, "name": "bob", "weapon": 0})), "killer {who:?}");
        b.respawned();
        assert_eq!(next("graves:back"), Some(json!({"id": ib, "name": "bob"})), "killer {who:?}");
    }
    drop((a, b, server));
    let _ = std::fs::remove_dir_all(root);
}

/// What `c` is sent until `done` says it has all it needs (or 10 s), in order: script events as
/// (name, first argument), notices as ("notice", text). A batch is kept whole.
fn collect(c: &Client, done: impl Fn(&[(String, serde_json::Value)]) -> bool) -> Vec<(String, serde_json::Value)> {
    let end = Instant::now() + Duration::from_secs(10);
    let mut out = Vec::new();
    while Instant::now() < end {
        for e in c.events() {
            match e {
                Event::Script { name, args } => out.push((name, args.first().cloned().unwrap_or_default())),
                Event::Notice(text) => out.push(("notice".into(), json!(text))),
                _ => {}
            }
        }
        if done(&out) {
            return out;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("not all of it came: {out:?}");
}

#[test]
fn a_resource_can_refuse_a_players_command_and_say_why() {
    let root = std::env::temp_dir().join(format!("sixm-veto-{}", std::process::id()));
    for (name, script) in [
        ("gate", r#"
            for _, name in {"hello", "bare", "long", "boom", "spin", "late", "both", "plain"} do
                register_command(name, function(src, args) net.emit(-1, "gate:ran", {name = name, src = src, args = args}) end)
            end
            net.on("gate:say", function(src) net.emit(-1, "gate:ran", {name = "said", src = src}) end)
            register_command("staff", function(src) net.emit(-1, "gate:ran", {name = "staff", src = src}) end, {restricted = true})
            on("command", function(src, name, args)
                net.emit(-1, "gate:asked", {src = src, name = name, args = args})
                if name == "hello" and args[1] == "no" then return false, "not \nnow" end
                if name == "late" then return false, "first reason" end
                if name == "bare" then return false end
                if name == "long" then return false, string.rep("x", 500) end
                if name == "boom" then error("handler broke") end
                if name == "spin" then while true do end end
                if name == "staff" then return false, "never read" end
            end)
            on("command", function(_, name)
                if name == "late" then return false, "second reason" end
            end)
        "#),
        ("also", r#"
            on("command", function(src, name) if name == "both" then return false, "also no" end end)
            on("command", function(src, name) if name == "late" then return false, "second handler" end end)
        "#),
    ] {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("resource.toml"), "server_scripts = [\"server.luau\"]\n").unwrap();
        std::fs::write(dir.join("server.luau"), script).unwrap();
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
    let server = rt.block_on(start(options, |_| {})).unwrap();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let l = log.clone();
    let resources = Resources::start(&server, root.clone(), Admins::default(), move |line| { eprintln!("{line}"); l.lock().unwrap().push(line) });
    let a = Client::connect(&server.addr.to_string(), "alice", Identity::generate().unwrap()).unwrap();
    until("alice is in", || a.view().id.is_some());
    let ia = a.view().id.unwrap();
    // Events reach a player once the server has their first state: ask until one does, then take the rest.
    a.send_state(PlayerState { seq: 1, pos: [0.0, 0.0, 0.0], ..PlayerState::default() });
    let mut heard = false;
    until("a first answer", || {
        a.command("plain warm");
        std::thread::sleep(Duration::from_millis(20));
        heard |= a.events().iter().any(|e| matches!(e, Event::Script { name, .. } if name == "gate:ran"));
        heard
    });
    // What the asking left behind comes before this one's answer: drop it all.
    a.command("plain drained");
    until("the last of it", || {
        a.events().iter().any(|e| matches!(e, Event::Script { name, args } if name == "gate:ran" && args[0]["args"] == json!(["drained"])))
    });
    // Sends `line`, then a command nothing refuses, and gives what came up to that one's answer.
    let run = |line: &str| {
        a.command(line);
        a.command("plain end");
        collect(&a, |seen| seen.iter().any(|(n, v)| n == "gate:ran" && v["args"] == json!(["end"])))
    };
    let names = |seen: &[(String, serde_json::Value)], what: &str| -> Vec<serde_json::Value> {
        seen.iter().filter(|(n, _)| n == what).map(|(_, v)| v.clone()).collect()
    };

    // Allowed: asked with who, the lower-case name and the words, then run.
    let seen = run("/HELLO Yes there");
    assert_eq!(names(&seen, "gate:asked")[0], json!({"src": ia, "name": "hello", "args": ["Yes", "there"]}));
    assert_eq!(names(&seen, "gate:ran")[0], json!({"name": "hello", "src": ia, "args": ["Yes", "there"]}));
    assert!(names(&seen, "notice").is_empty());

    // Refused with a reason: they see the reason, and the command did not run.
    let seen = run("hello no");
    assert_eq!(names(&seen, "notice"), vec![json!("not now")]);
    assert_eq!(names(&seen, "gate:ran").len(), 1, "only the command after it ran: {seen:?}");

    // Refused without one: the plain text. A reason too long is cut.
    let seen = run("bare");
    assert_eq!(names(&seen, "notice"), vec![json!("/bare is not allowed right now")]);
    assert_eq!(names(&seen, "gate:ran").len(), 1);
    let seen = run("long");
    assert_eq!(names(&seen, "notice"), vec![json!("x".repeat(200))]);
    assert_eq!(names(&seen, "gate:ran").len(), 1);

    // A handler that errors lets the command run, and the error is logged.
    let seen = run("boom");
    assert!(names(&seen, "notice").is_empty());
    assert_eq!(names(&seen, "gate:ran").len(), 2, "boom ran: {seen:?}");
    assert!(log.lock().unwrap().iter().any(|l| l.contains("[gate]") && l.contains("handler broke")), "{:?}", log.lock().unwrap());

    // A handler that never ends is stopped at the scripts' time limit, and the command runs.
    let seen = run("spin");
    assert!(names(&seen, "notice").is_empty());
    assert_eq!(names(&seen, "gate:ran").len(), 2, "spin ran: {seen:?}");
    assert!(log.lock().unwrap().iter().any(|l| l.contains("[gate]") && l.contains("took longer")), "{:?}", log.lock().unwrap());

    // A different resource cannot veto the owner's command.
    let seen = run("both");
    assert!(names(&seen, "notice").is_empty());
    assert_eq!(names(&seen, "gate:ran").len(), 2);
    // The first handler in the command's own resource wins.
    let seen = run("late");
    assert_eq!(names(&seen, "notice"), [json!("first reason")]);
    assert_eq!(names(&seen, "gate:ran").len(), 1);
    assert!(log.lock().unwrap().iter().any(|l| l.contains("[gate] refused command /hello")));

    // Not asked at all: a command nobody has, and a restricted one a player may not run.
    let seen = run("nothing");
    assert_eq!(names(&seen, "notice").len(), 1);
    assert!(names(&seen, "notice")[0].as_str().unwrap().contains("unknown command /nothing"));
    assert_eq!(names(&seen, "gate:asked").len(), 1, "only the command after it: {seen:?}");
    let seen = run("staff");
    assert!(names(&seen, "notice")[0].as_str().unwrap().contains("only an admin may"), "{seen:?}");
    assert_eq!(names(&seen, "gate:asked").len(), 1, "{seen:?}");

    // A net event from the player (chat text is one) is not a command: nothing is asked.
    a.emit("gate:say", vec![]);
    let seen = run("plain after");
    assert_eq!(names(&seen, "gate:ran").iter().filter(|v| v["name"] == "said").count(), 1, "{seen:?}");
    let asked: Vec<_> = names(&seen, "gate:asked").iter().map(|v| v["name"].clone()).collect();
    assert_eq!(asked, vec![json!("plain"), json!("plain")], "only the two commands were asked: {seen:?}");

    // The console is never asked, so a handler cannot lock the server's owner out, whatever it says.
    assert_eq!(resources.console("both"), "");
    assert_eq!(resources.console("staff"), "");
    let seen = run("plain again");
    assert_eq!(names(&seen, "gate:ran").iter().filter(|v| v["src"] == 0).count(), 2, "both ran as the console: {seen:?}");
    let asked = names(&seen, "gate:asked");
    assert!(asked.len() == 2 && asked.iter().all(|v| v["src"] == ia), "only the two player commands were asked: {seen:?}");

    drop((a, server));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn refusal_audit_is_bounded_and_strips_control_characters() {
    let now = Instant::now();
    let mut log = super::RefusalLog::default();
    for _ in 0..8 {
        assert_eq!(log.note(now), (true, 0));
    }
    for _ in 0..5 {
        assert_eq!(log.note(now), (false, 0));
    }
    assert_eq!(log.note(now + Duration::from_secs(1)), (true, 5));
    assert_eq!(super::refusal_text(" hi\nthere\x07 ", 20), "hithere");
}

#[test]
fn preflight_reads_server_scripts_as_text_even_if_bundled_as_ui_assets() {
    let root = std::env::temp_dir().join(format!("sixm-preflight-{}", Identity::generate().unwrap().public_hex()));
    let resource = root.join("fixture");
    std::fs::create_dir_all(&resource).unwrap();
    let assets: [(&str, &[u8]); 3] = [
        ("resource.toml", br#"
            server_scripts = ["part.png"]
            ui_page = "index.html"
            files = ["part.png"]
        "#),
        ("index.html", b"<!doctype html><title>fixture</title>"),
        ("part.png", b"\xff"),
    ];
    for (path, bytes) in assets {
        std::fs::write(resource.join(path), bytes).unwrap();
    }
    let errors = check_declarations(&root);
    for (path, _) in assets {
        std::fs::remove_file(resource.join(path)).unwrap();
    }
    std::fs::remove_dir(resource).unwrap();
    std::fs::remove_dir(root).unwrap();
    assert_eq!(errors, ["fixture: part.png: server source is not UTF-8"]);
}
