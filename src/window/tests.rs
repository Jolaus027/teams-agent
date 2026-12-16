use super::*;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{PhysicalSize, Rgb8Pixel};

#[test]
fn merging_keeps_the_rows_that_stay() {
    let model = VecModel::from(vec![("a", 1), ("b", 1), ("c", 1)]);
    let wanted = vec![("c", 1), ("a", 2), ("d", 1)];
    merge(&model, wanted.clone(), |r| r.0, PartialEq::eq);
    assert_eq!(model.iter().collect::<Vec<_>>(), wanted);
    merge(&model, Vec::new(), |r| r.0, PartialEq::eq);
    assert_eq!(model.row_count(), 0);
}

/// The service is never reached: the socket is looked up in an empty folder.
fn away_from_the_service() {
    let empty = std::env::temp_dir().join(format!("teams-agent-none-{}", std::process::id()));
    // SAFETY: a test; nothing in this program changes the environment while tests run.
    unsafe { std::env::set_var("TEAMS_AGENT_DATA", empty) };
    assert!(api::state().is_err());
}

#[test]
fn a_reply_is_sent_as_it_reads_on_the_screen() {
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
    away_from_the_service();
    i_slint_backend_testing::init_no_event_loop();
    let (poll, _polled) = channel();
    let window = Window::new(poll, Target::Replies).unwrap();
    window.ui.window().set_size(slint::LogicalSize::new(1000.0, 900.0));
    window.ui.show().unwrap();
    window.receive(Ok(view::tests::sample().state));
    assert_eq!(window.view.borrow().page, REPLIES, "opens where the notification points");

    let press = |label: &str| {
        let found: Vec<_> = ElementHandle::find_by_accessible_label(&window.ui, label).collect();
        assert!(!found.is_empty(), "no element {label:?}");
        found[0].invoke_accessible_default_action();
    };
    let areas = || ElementQuery::from_root(&window.ui).match_descendants().match_accessible_role(AccessibleRole::TextInput).find_all();
    let area = areas().into_iter().find(|e| e.accessible_value().as_deref() == Some("ano")).expect("the draft");
    area.set_accessible_value("ano, idem");

    // A new message arrives while the user writes, and an older draft is gone.
    let mut state = view::tests::sample().state;
    state.drafts[1].id = 9;
    window.receive(Ok(state));
    // A field shows up once for each element it is made of, so look at what is where.
    let mut shown: Vec<_> = areas()
        .iter()
        .filter_map(|e| Some((e.absolute_position().y as i32 / 100, e.accessible_value().filter(|t| t.starts_with("ano"))?)))
        .collect();
    shown.sort();
    shown.dedup();
    let texts: Vec<_> = shown.into_iter().map(|(_, text)| text).collect();
    assert_eq!(texts, ["ano, idem", "ano"]);

    press("Send");
    let view = window.view.borrow();
    assert_eq!(view.edits[&1], "ano, idem");
    assert_eq!(view.sending.iter().collect::<Vec<_>>(), [&1]);
    drop(view);

    // The assistant prepared a message. Only the button sends it, with the text on the screen.
    let mut state = view::tests::sample().state;
    state.talk = vec![crate::store::Turn { id: 7, who: "agent".into(), text: "Pripravene.".into(), at: state.now }];
    state.drafts[0] = crate::store::Draft { id: 30, message: "talk-7-0".into(), state: "proposed".into(), text: "pridem neskor".into(), ..state.drafts[0].clone() };
    window.receive(Ok(state));
    press("Assistant, 1");
    assert_eq!(window.view.borrow().page, ASSISTANT);
    let area = areas().into_iter().find(|e| e.accessible_value().as_deref() == Some("pridem neskor")).expect("the card");
    area.set_accessible_value("pridem o 10 minut");
    assert!(!window.view.borrow().sending.contains(&30));
    press("Send");
    assert!(window.view.borrow().sending.contains(&30));
    assert_eq!(window.view.borrow().edits[&30], "pridem o 10 minut");

    press("Inbox, 2");
    assert_eq!(window.view.borrow().page, INBOX);
    press("ALG");
    assert_eq!(window.view.borrow().subject, "ALG");
    press("Title 3, ALG, General · Učiteľ · 1 attached, 12:00");
    assert!(window.view.borrow().open.contains(&3));
}

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

/// Draws the pages with the state of the running service into PNG files:
/// `TEAMS_AGENT_SHOTS=/some/folder cargo test --release pictures -- --ignored --nocapture`
#[test]
#[ignore = "needs the running service"]
fn pictures() {
    let folder = PathBuf::from(std::env::var("TEAMS_AGENT_SHOTS").expect("TEAMS_AGENT_SHOTS"));
    prefer_colour_emoji();
    let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(screen.clone()))).unwrap();
    let (poll, _polled) = channel();
    let window = Window::new(poll, Target::Inbox).unwrap();
    window.ui.show().unwrap();

    let draw = |name: &str, width: u32, height: u32| {
        screen.set_size(PhysicalSize::new(width, height));
        for _ in 0..5 {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(40));
        }
        screen.request_redraw();
        let mut pixels = vec![Rgb8Pixel::default(); (width * height) as usize];
        let start = std::time::Instant::now();
        screen.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, width as usize);
        });
        println!("{name}: drawn in {:.1} ms", start.elapsed().as_secs_f64() * 1e3);
        let bytes = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        image::RgbImage::from_raw(width, height, bytes).unwrap().save(folder.join(format!("{name}.png"))).unwrap();
    };
    draw("0-loading", 900, 500);
    window.receive(api::state());
    draw("1-inbox", 1180, 1000);
    let first = window.view.borrow().entries()[0].id;
    window.change(|view| {
        view.open.insert(first);
    });
    draw("2-message", 1180, 1400);
    let dark = |on: bool| {
        use i_slint_core::{items::ColorScheme, window::WindowInner};
        WindowInner::from_pub(window.ui.window()).context().set_color_scheme(if on { ColorScheme::Dark } else { ColorScheme::Light });
    };
    dark(true);
    draw("2-dark", 1500, 1000);
    dark(false);
    for (page, name) in [(RESULTS, "12-results"), (RULES, "11-rules"), (DEADLINES, "3-deadlines"), (REPLIES, "4-replies"), (FILES, "5-files"), (CHANNELS, "6-channels")] {
        window.go(page);
        draw(name, 1180, 900);
    }
    window.go(RESULTS);
    let log = window.models.results.iter().find(|r| r.is_log && r.note.contains("error"));
    log.iter().for_each(|row| window.change(|view| { view.open.insert(row.id.into()); }));
    draw("13-log", 1180, 2600);
    draw("13-log", 1180, 2600);
    draw("13-log-small", 680, 900);
    window.go(ASSISTANT);
    draw("10-assistant", 1180, 2000);
    draw("10-assistant", 1180, 2000);
    dark(true);
    draw("10-assistant-dark", 760, 900);
    dark(false);
    let last = window.view.borrow().state.items.iter().rev().find(|i| !i.done && i.level == "normal").unwrap().id;
    window.show(&Target::Item(last));
    draw("1-reveal", 1180, 900);
    draw("1-reveal", 1180, 900);
    // Invented chats, nothing here reaches the service.
    let mut state = view::tests::sample().state;
    state.items[0].body = "🙂 ☺️ 👍 ✅ ⚠️ → plain".into();
    window.receive(Ok(state));
    window.go(REPLIES);
    window.say("Rusty Teams shows the reply as a card, press Send there");
    draw("7-drafts", 1180, 900);
    window.go(INBOX);
    draw("8-small", 680, 600);
    window.receive(Err(anyhow::anyhow!("the service is not running")));
    draw("9-offline", 900, 500);
}
