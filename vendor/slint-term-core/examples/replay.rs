use serde_json::{Value, json};
use slint_term_core::*;
fn snapshot(t: &Terminal, writes: &mut Vec<String>, osc: &mut Vec<String>) -> Value {
    fn ink(c: Ink) -> Value {
        match c {
            Ink::Indexed(i) => json!(["index", i]),
            Ink::Rgb(r, g, b) => json!(["rgb", u32::from_be_bytes([0, r, g, b])]),
            _ => Value::Null,
        }
    }
    let lines: Vec<_> = (0..usize::from(t.size().rows()))
        .map(|y| {
            t.row(y)
                .iter()
                .map(|c| {
                    json!([
                        c.text,
                        c.width,
                        ink(c.fg),
                        ink(c.bg),
                        c.bold,
                        c.italic,
                        c.underline,
                        c.inverse,
                        c.dim,
                        c.strike
                    ])
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let cursor = t.screen_cursor();
    let wrapped = (0..lines.len())
        .map(|y| t.row_is_wrapped(y))
        .collect::<Vec<_>>();
    let tracking = match t.mouse_mode() {
        MouseMode::None => "none",
        MouseMode::X10 => "x10",
        MouseMode::Click => "vt200",
        MouseMode::Drag => "drag",
        MouseMode::Motion => "any",
    };
    json!({"lines":lines,"wrapped":wrapped,"tracking":tracking,"cursor":cursor,"history":t.history_lines(),"offset":t.offset(),"alternate":t.alternate(),"selection":t.selection().unwrap_or_default(),"writes":std::mem::take(writes),"osc":std::mem::take(osc)})
}
fn main() {
    let traces: Vec<Value> =
        serde_json::from_slice(&std::fs::read(std::env::args().nth(1).unwrap()).unwrap()).unwrap();
    let mut results = Vec::new();
    for trace in traces {
        let n = |v: &Value| v.as_u64().unwrap() as u16;
        let mut t = Terminal::new(TerminalSize::new(n(&trace["cols"]), n(&trace["rows"])));
        let (mut frames, mut writes, mut osc) = (Vec::new(), Vec::new(), Vec::new());
        for step in trace["steps"].as_array().unwrap() {
            match step[0].as_str().unwrap() {
                "data" => t.feed(step[1].as_str().unwrap().as_bytes()),
                "hex" => {
                    let s = step[1].as_str().unwrap();
                    let bytes = (0..s.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                        .collect::<Vec<_>>();
                    t.feed(&bytes);
                }
                "resize" => t.resize(TerminalSize::new(n(&step[1]), n(&step[2]))),
                "clear" => t.clear(),
                "mouse" => {
                    let action = match step[1].as_str().unwrap() {
                        "mousedown" => MouseAction::Press,
                        "mousemove" => MouseAction::Move,
                        "mouseup" => MouseAction::Release,
                        other => panic!("{other}"),
                    };
                    if let Some(data) = t.mouse_input(MouseInput {
                        action,
                        button: Button::Right,
                        col: n(&step[2]),
                        row: n(&step[3]),
                        modifiers: Modifiers::default(),
                    }) && !data.is_empty()
                    {
                        writes.push(String::from_utf8(data).unwrap());
                    }
                }
                "select" => t.select(
                    (n(&step[1]), n(&step[2])),
                    (n(&step[1]) + n(&step[3]) - 1, n(&step[2])),
                ),
                "paste" => {
                    writes.push(String::from_utf8(t.paste(step[1].as_str().unwrap())).unwrap())
                }
                "key" => {
                    let name = step[1].as_str().unwrap();
                    let key = match name {
                        "ArrowUp" => Key::Up,
                        "ArrowDown" => Key::Down,
                        "ArrowLeft" => Key::Left,
                        "ArrowRight" => Key::Right,
                        "Home" => Key::Home,
                        "End" => Key::End,
                        "PageUp" => Key::PageUp,
                        "PageDown" => Key::PageDown,
                        "Insert" => Key::Insert,
                        "Delete" => Key::Delete,
                        "Backspace" => Key::Backspace,
                        "Tab" => Key::Tab,
                        "Enter" => Key::Enter,
                        "Escape" => Key::Escape,
                        s if s.starts_with('F') && s.len() > 1 => {
                            Key::Function(s[1..].parse().unwrap())
                        }
                        text => Key::Text(text.into()),
                    };
                    let mods = step.get(2).and_then(Value::as_str).unwrap_or("");
                    let data = t.key(
                        key,
                        Modifiers {
                            ctrl: mods.contains("ctrl"),
                            shift: mods.contains("shift"),
                            alt: mods.contains("alt"),
                        },
                    );
                    if !data.is_empty() {
                        writes.push(String::from_utf8(data).unwrap());
                    }
                }
                "reset" => t.reset(),
                "scroll" => t.scroll(step[1].as_i64().unwrap() as i32),
                "snap" => frames.push(snapshot(&t, &mut writes, &mut osc)),
                op => panic!("unknown operation {op}"),
            }
            for e in t.drain_events() {
                match e {
                    TerminalEvent::Write(b) => writes.push(String::from_utf8(b).unwrap()),
                    TerminalEvent::Osc(777, s) => osc.push(s),
                    _ => {}
                }
            }
        }
        frames.push(snapshot(&t, &mut writes, &mut osc));
        results.push(json!({"name":trace["name"],"frames":frames}));
    }
    println!("{}", serde_json::to_string(&results).unwrap());
}
