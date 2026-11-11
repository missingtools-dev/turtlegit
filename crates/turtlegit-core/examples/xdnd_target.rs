//! A tiny XDND *target* for testing drags out of TurtleGIT under Xvfb (docs/dev/dnd_out.sh).
//!
//! `xdnd_target <result-file> <x> <y> <w> <h> [timeout-secs]` maps an XdndAware window (no window
//! manager needed), accepts whatever is dragged onto it with the action the source proposes,
//! fetches `text/uri-list`, answers XdndFinished and writes two lines to the result file:
//! `ACTION <XdndActionCopy|XdndActionMove>` and one `URI <uri>` per item. It also writes `READY`
//! to stdout once the window is mapped.

use std::io::Write;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
    WindowClass, CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let out = a.get(1).expect("result file").clone();
    let n = |i: usize| a[i].parse::<i32>().expect("number");
    let (x, y, w, h) = (n(2) as i16, n(3) as i16, n(4) as u16, n(5) as u16);
    let timeout = Duration::from_secs(a.get(6).map_or(30, |s| s.parse().expect("secs")));

    let (conn, screen) = x11rb::connect(None).expect("X display");
    let root = conn.setup().roots[screen].root;
    let atom = |name: &str| -> Atom {
        conn.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let (aware, position, status, drop, finished, selection, enter) = (
        atom("XdndAware"),
        atom("XdndPosition"),
        atom("XdndStatus"),
        atom("XdndDrop"),
        atom("XdndFinished"),
        atom("XdndSelection"),
        atom("XdndEnter"),
    );
    let uri_list = atom("text/uri-list");
    let prop = atom("TG_TEST_DATA");

    let win = conn.generate_id().unwrap();
    conn.create_window(
        0,
        win,
        root,
        x,
        y,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0x00_20_a0_20)
            .event_mask(EventMask::STRUCTURE_NOTIFY),
    )
    .unwrap();
    conn.change_property32(PropMode::REPLACE, win, aware, AtomEnum::ATOM, &[5])
        .unwrap();
    conn.map_window(win).unwrap();
    conn.flush().unwrap();
    println!("READY");
    std::io::stdout().flush().unwrap();

    let send = |dest: u32, ty: Atom, data: [u32; 5]| {
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: dest,
            type_: ty,
            data: data.into(),
        };
        conn.send_event(false, dest, EventMask::NO_EVENT, ev)
            .unwrap();
        conn.flush().unwrap();
    };

    let start = Instant::now();
    let mut source = 0;
    let mut action: Atom = 0;
    let mut entered_types = Vec::new();
    while start.elapsed() < timeout {
        let Some(ev) = conn.poll_for_event().unwrap() else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        match ev {
            Event::ClientMessage(m) => {
                let d = m.data.as_data32();
                if m.type_ == enter {
                    source = d[0];
                    entered_types = d[2..5].to_vec();
                } else if m.type_ == position {
                    action = d[4];
                    // accept with the proposed action, no silence rectangle
                    send(d[0], status, [win, 1, 0, 0, action]);
                } else if m.type_ == drop {
                    conn.convert_selection(win, selection, uri_list, prop, d[2])
                        .unwrap();
                    conn.flush().unwrap();
                }
            }
            Event::SelectionNotify(n) => {
                let mut text = String::new();
                if n.property != x11rb::NONE {
                    let r = conn
                        .get_property(true, win, prop, AtomEnum::ANY, 0, 1 << 20)
                        .unwrap()
                        .reply()
                        .unwrap();
                    text = String::from_utf8_lossy(&r.value).into_owned();
                }
                let name =
                    String::from_utf8(conn.get_atom_name(action).unwrap().reply().unwrap().name)
                        .unwrap();
                let mut report = format!("ACTION {name}\n");
                report.push_str(&format!("TYPES {}\n", entered_types.contains(&uri_list)));
                for l in text.lines().filter(|l| !l.is_empty()) {
                    report.push_str(&format!("URI {l}\n"));
                }
                std::fs::write(&out, report).unwrap();
                send(source, finished, [win, 1, action, 0, 0]);
                // a round trip, so the server has handled the message before we disconnect
                conn.get_input_focus().unwrap().reply().unwrap();
                return;
            }
            _ => {}
        }
    }
    std::fs::write(&out, "TIMEOUT\n").unwrap();
}
