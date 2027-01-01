//! Exercise the real Slint rail without a native window, event loop or GPU.
use slint::ComponentHandle;
use slint::platform::{software_renderer::MinimalSoftwareWindow, Platform, WindowAdapter};
use std::{cell::Cell, rc::Rc, time::Duration};

slint::slint! {
    #[edition = "1.19"]
    import { HorizontalScroll, Nav, Ts, Presence, ContentTransition } from "../ui/ts.slint";
    import { PosterCard } from "../ui/shell.slint";
    export component RailTest inherits Window {
        in property <length> limit: 1000px;
        out property <length> offset: rail.offset;
        out property <bool> animated: Ts.med > 0ms;
        out property <bool> blur: Ts.glass-blur > 0px;
        public function settings(low: bool, reduced: bool) {
            Ts.low-effects = low;
            Ts.reduce-motion = reduced;
        }
        public function step(d: length) { rail.step(d); }
        public function wheel(dx: length, dy: length, shift: bool) -> bool {
            return rail.wheel(dx, dy, shift);
        }
        in property <bool> opened;
        in property <string> section;
        menu := Presence { active: root.opened; }
        content := ContentTransition { key: root.section; }
        out property <float> pop: menu.progress;
        out property <bool> mounted: menu.mounted;
        out property <float> reveal: content.progress;
        rail := HorizontalScroll { limit: root.limit; }
        in property <bool> scrolling;
        out property <bool> highlighted: poster.hot;
        public function select-poster() { poster.focus(); }
        public function keys(on: bool) { Nav.shown = on; }
        poster := PosterCard { scrolling: root.scrolling; }
    }
}

struct Clock(Rc<Cell<Duration>>);
impl Platform for Clock {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(Default::default()))
    }
    fn duration_since_start(&self) -> Duration { self.0.get() }
}

#[test]
fn op109_rail_input_and_motion_preferences() {
    let time = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(Clock(time.clone()))).unwrap();
    let advance = |ms| {
        time.set(time.get() + Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
    };
    // The rail's critical spring has a 322 ms period and needs longer to rest.
    let settle = 1000;
    let rail = RailTest::new().unwrap();
    rail.window().dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
    rail.invoke_select_poster();
    // Focus shows only once the keyboard or a gamepad moves it.
    assert!(!rail.get_highlighted());
    rail.invoke_keys(true);
    assert!(rail.get_highlighted());
    rail.set_scrolling(true);
    assert!(rail.get_highlighted());
    for low in [false, true] {
        for reduced in [false, true] {
            rail.invoke_settings(low, reduced);
            advance(1);
            // Either switch stops all motion (docs/DESIGN.md).
            let still = low || reduced;
            assert_eq!(rail.get_animated(), !still);
            assert_eq!(rail.get_blur(), !still);
            assert!(!rail.invoke_wheel(0., -40., false));
            assert!(rail.invoke_wheel(0., -20., true));
            for _ in 0..80 { assert!(rail.invoke_wheel(-0.25, 0., false)); }
            assert_eq!(rail.get_offset(), 40.);
            rail.invoke_step(200.);
            rail.invoke_step(200.);
            if still { assert_eq!(rail.get_offset(), 440.); }
            advance(settle);
            assert_eq!(rail.get_offset(), 440.);
            rail.invoke_step(200.);
            advance(35);
            let moving = rail.get_offset();
            if !still { assert!(moving > 440. && moving < 640.); }
            assert!(rail.invoke_wheel(1.5, 0., false));
            advance(settle);
            assert_eq!(rail.get_offset(), moving - 1.5);
            rail.set_limit(150.);
            advance(1);
            assert_eq!(rail.get_offset(), 150.);
            assert!(!rail.invoke_wheel(-2., 0., false));
            rail.set_limit(1000.);
            advance(settle);
            assert_eq!(rail.get_offset(), 150.);
            assert!(rail.invoke_wheel(200., 0., false));
            assert!(!rail.invoke_wheel(1., 0., false));
        }
    }
}

#[test]
fn op109_reversing_a_menu_and_replacing_content() {
    let time = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(Clock(time.clone()))).unwrap();
    let advance = |ms| {
        time.set(time.get() + Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
    };
    let ui = RailTest::new().unwrap();
    advance(1);
    assert!(!ui.get_mounted());
    assert_eq!(ui.get_reveal(), 1.);
    ui.set_opened(true);
    ui.set_section("a".into());
    advance(1);
    assert!(ui.get_mounted());
    let _ = ui.get_pop();
    advance(55);
    let pop = ui.get_pop();
    let reveal = ui.get_reveal();
    assert!(pop > 0. && pop < 1., "menu {pop}");
    assert!(reveal > 0. && reveal < 1., "content {reveal}");
    ui.set_opened(false);
    ui.set_section("b".into());
    advance(1);
    assert!(ui.get_mounted());
    assert!((ui.get_pop() - pop).abs() < 0.04);
    assert!((ui.get_reveal() - reveal).abs() < 0.04);
    advance(260);
    assert!(!ui.get_mounted());
    assert_eq!(ui.get_reveal(), 1.);
    ui.invoke_settings(false, true);
    ui.set_opened(true);
    ui.set_section("c".into());
    advance(1);
    assert_eq!(ui.get_pop(), 1.);
    assert_eq!(ui.get_reveal(), 1.);
    ui.set_opened(false);
    assert!(!ui.get_mounted());
}
