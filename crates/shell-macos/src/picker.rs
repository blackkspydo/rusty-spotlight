//! Shared native 3-column AI model & thinking-level picker popover.
//!
//! Layout:
//!   1. Left icon rail (~46 pt): Auto / Same-as-Ask star + providers in effective
//!      priority order, followed by unavailable/uninstalled providers dimmed.
//!   2. Middle column (~272 pt): `NSSearchField` + scrollable list of models
//!      with active checkmark and `⌘1`–`⌘9` badges + `"Use ‘<typed>’"` fallback.
//!   3. Right column (~142 pt): `Thinking Level` (`Default`, `Low`, `Medium`,
//!      `High`, `Extra`) — automatically hidden for Apple Intelligence, Auto,
//!      Same-as-Ask, and custom tools without effort support.

use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBorderType, NSBox, NSBoxType, NSButton, NSColor, NSControlTextEditingDelegate,
    NSEvent, NSEventMask, NSEventModifierFlags, NSFont, NSFontWeightMedium, NSFontWeightSemibold,
    NSImage, NSImageSymbolConfiguration, NSLineBreakMode, NSPopover, NSPopoverBehavior,
    NSPopoverDelegate, NSScrollView, NSSearchField, NSTextAlignment, NSTextField,
    NSTextFieldDelegate, NSTitlePosition, NSView, NSViewController,
};
use objc2_foundation::{NSInteger, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRectEdge, NSSize, NSString};

use crate::{apple_ai, ask, config};

const RAIL_W: f64 = 48.0;
const MODELS_W: f64 = 276.0;
const EFFORT_W: f64 = 168.0;
const POPOVER_H: f64 = 308.0;
const ROW_H: f64 = 28.0;

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn symbol(name: &str, size: f64) -> Option<Retained<NSImage>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), None)?;
    let cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, unsafe { NSFontWeightMedium });
    image.imageWithSymbolConfiguration(&cfg)
}

fn rounded_box(radius: f64, mtm: MainThreadMarker) -> Retained<NSBox> {
    let b = NSBox::new(mtm);
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setBorderWidth(0.0);
    b.setCornerRadius(radius);
    b.setFillColor(&NSColor::clearColor());
    b
}

fn label(text: &str, size: f64, secondary: bool, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&ns(text), mtm);
    l.setFont(Some(&NSFont::systemFontOfSize(size)));
    if secondary {
        l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    }
    l.setSelectable(false);
    l
}

/// What the picker commits back to its caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    /// `""` means Auto (in Ask scope) or Same as Ask (in Scripts scope).
    pub provider: String,
    pub model: String,
    pub effort: String,
}

#[derive(Clone)]
struct ModelEntry {
    id: String,
    label: String,
    is_special_inherit: bool,
}

struct PickerState {
    scope: ask::Scope,
    ask_cfg: config::Ask,
    apple: apple_ai::Status,
    /// Providers shown in the left rail (`""` = Auto / Same as Ask first, then all known providers).
    rail_providers: Vec<String>,
    /// Currently browsed provider in the left rail.
    browsing_provider: String,
    /// Currently saved selection (for checkmarks).
    selected: Selection,
    /// Current search filter text.
    query: String,
    /// Currently visible model entries in the middle column.
    visible_models: Vec<ModelEntry>,
    /// Currently visible effort options in the right column (per-model from agent catalog).
    visible_efforts: Vec<ask::EffortOption>,
    /// Keyboard highlight index in `visible_models`.
    highlighted: usize,
    /// Views we rebuild on state change.
    popover: Retained<NSPopover>,
    root: Retained<NSView>,
    rail_scroll: Retained<NSScrollView>,
    rail_view: Retained<NSView>,
    models_scroll: Retained<NSScrollView>,
    models_doc: Retained<NSView>,
    search: Retained<NSSearchField>,
    effort_sep: Retained<NSBox>,
    effort_view: Retained<NSView>,
    /// Local key monitor active while popover is shown.
    key_monitor: Option<Retained<AnyObject>>,
    /// Callback fired when the user commits a change (invoked outside `STATE` borrow).
    on_select: Rc<dyn Fn(Selection)>,
}

thread_local! {
    static STATE: RefCell<Option<PickerState>> = const { RefCell::new(None) };
    static TARGET: RefCell<Option<Retained<PickerTarget>>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RSModelPickerTarget"]
    struct PickerTarget;

    unsafe impl NSObjectProtocol for PickerTarget {}

    unsafe impl NSPopoverDelegate for PickerTarget {
        #[unsafe(method(popoverDidClose:))]
        fn popover_did_close(&self, notification: &NSNotification) {
            let matches_current = notification
                .object()
                .is_some_and(|obj| {
                    STATE.with_borrow(|slot| {
                        slot.as_ref().is_some_and(|st| {
                            std::ptr::eq(
                                Retained::as_ptr(&obj) as *const (),
                                Retained::as_ptr(&st.popover) as *const (),
                            )
                        })
                    })
                });
            if matches_current {
                cleanup();
            }
        }
    }

    unsafe impl NSControlTextEditingDelegate for PickerTarget {
        #[unsafe(method(controlTextDidChange:))]
        fn text_did_change(&self, _notification: &NSNotification) {
            on_search_changed();
        }
    }

    unsafe impl NSTextFieldDelegate for PickerTarget {}

    impl PickerTarget {
        #[unsafe(method(railClicked:))]
        fn rail_clicked(&self, sender: &NSButton) {
            on_rail_clicked(sender.tag() as usize);
        }

        #[unsafe(method(modelClicked:))]
        fn model_clicked(&self, sender: &NSButton) {
            on_model_clicked(sender.tag() as usize, true);
        }

        #[unsafe(method(effortClicked:))]
        fn effort_clicked(&self, sender: &NSButton) {
            on_effort_clicked(sender.tag() as usize);
        }
    }
);

impl PickerTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

fn target(mtm: MainThreadMarker) -> Retained<PickerTarget> {
    TARGET.with_borrow_mut(|slot| {
        slot.get_or_insert_with(|| PickerTarget::new(mtm)).clone()
    })
}

/// Close any currently visible picker popover and remove its key monitor.
pub fn close() {
    let pop = STATE.with_borrow(|s| s.as_ref().map(|st| st.popover.clone()));
    cleanup();
    if let Some(pop) = pop {
        pop.setDelegate(None);
        unsafe { pop.performClose(None) };
    }
}

fn cleanup() {
    if let Some(mut st) = STATE.take() {
        if let Some(monitor) = st.key_monitor.take() {
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }
}

/// Open the 3-column AI picker popover anchored to `anchor`.
pub fn show(
    anchor: &NSView,
    edge: NSRectEdge,
    scope: ask::Scope,
    ask_cfg: config::Ask,
    current: Selection,
    on_select: impl Fn(Selection) + 'static,
    mtm: MainThreadMarker,
) {
    // Toggle closed if already open.
    if STATE.with_borrow(Option::is_some) {
        close();
        return;
    }
    if anchor.window().is_none() {
        return;
    }

    // Refresh Apple Intelligence availability and agent model catalogs whenever the picker opens.
    let apple = apple_ai::refresh_status();
    ask::refresh_model_catalogs();
    let mut rail_providers = vec![String::new()]; // "" = Auto (Ask) or Same as Ask (Scripts)
    rail_providers.extend(ask::picker_provider_order(&ask_cfg, &apple));

    let browsing_provider = rail_providers
        .iter()
        .find(|p| {
            p.eq_ignore_ascii_case(&current.provider)
                && (p.is_empty() || ask::is_provider_installed(&ask_cfg, p, &apple))
        })
        .cloned()
        .unwrap_or_default();

    let tgt = target(mtm);
    let tgt_obj: &AnyObject = &tgt;

    let initial_efforts = ask::effort_options_for(&browsing_provider, &current.model);
    let initial_w = if !initial_efforts.is_empty() {
        RAIL_W + MODELS_W + EFFORT_W
    } else {
        RAIL_W + MODELS_W
    };

    let root = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(initial_w, POPOVER_H)),
    );

    // Left rail (scrollable when >7 providers) + vertical divider
    let rail_bg = rounded_box(0.0, mtm);
    rail_bg.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.035));
    rail_bg.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(RAIL_W, POPOVER_H)));
    root.addSubview(&rail_bg);

    let rail_scroll = NSScrollView::initWithFrame(
        NSScrollView::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(RAIL_W, POPOVER_H)),
    );
    rail_scroll.setDrawsBackground(false);
    rail_scroll.setBorderType(NSBorderType::NoBorder);
    rail_scroll.setHasVerticalScroller(false);
    let rail_view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(RAIL_W, POPOVER_H)),
    );
    rail_scroll.setDocumentView(Some(&rail_view));
    root.addSubview(&rail_scroll);

    let rail_sep = NSBox::new(mtm);
    rail_sep.setBoxType(NSBoxType::Separator);
    rail_sep.setFrame(NSRect::new(NSPoint::new(RAIL_W, 0.0), NSSize::new(1.0, POPOVER_H)));
    root.addSubview(&rail_sep);

    // Middle column: search field + scrollable model list
    let search = NSSearchField::initWithFrame(
        NSSearchField::alloc(mtm),
        NSRect::new(NSPoint::new(RAIL_W + 10.0, POPOVER_H - 36.0), NSSize::new(MODELS_W - 20.0, 26.0)),
    );
    search.setPlaceholderString(Some(&ns("Search models…")));
    unsafe {
        let _: () = msg_send![&*search, setDelegate: tgt_obj];
    }
    root.addSubview(&search);

    let models_scroll = NSScrollView::initWithFrame(
        NSScrollView::alloc(mtm),
        NSRect::new(NSPoint::new(RAIL_W + 6.0, 8.0), NSSize::new(MODELS_W - 12.0, POPOVER_H - 52.0)),
    );
    models_scroll.setDrawsBackground(false);
    models_scroll.setBorderType(NSBorderType::NoBorder);
    models_scroll.setHasVerticalScroller(true);
    models_scroll.setAutohidesScrollers(true);
    let models_doc = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
    models_scroll.setDocumentView(Some(&models_doc));
    root.addSubview(&models_scroll);

    // Right column: vertical divider + effort column
    let effort_sep = NSBox::new(mtm);
    effort_sep.setBoxType(NSBoxType::Separator);
    effort_sep.setFrame(NSRect::new(NSPoint::new(RAIL_W + MODELS_W, 0.0), NSSize::new(1.0, POPOVER_H)));
    root.addSubview(&effort_sep);

    let effort_view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(RAIL_W + MODELS_W + 1.0, 0.0), NSSize::new(EFFORT_W - 1.0, POPOVER_H)),
    );
    root.addSubview(&effort_view);

    let vc = NSViewController::new(mtm);
    vc.setView(&root);

    let popover = NSPopover::new(mtm);
    popover.setBehavior(NSPopoverBehavior::Transient);
    popover.setAnimates(true);
    popover.setContentViewController(Some(&vc));
    popover.setContentSize(NSSize::new(initial_w, POPOVER_H));
    popover.setDelegate(Some(ProtocolObject::from_ref(&*tgt)));

    STATE.set(Some(PickerState {
        scope,
        ask_cfg,
        apple,
        rail_providers,
        browsing_provider,
        selected: current,
        query: String::new(),
        visible_models: Vec::new(),
        visible_efforts: Vec::new(),
        highlighted: 0,
        popover: popover.clone(),
        root,
        rail_scroll,
        rail_view,
        models_scroll,
        models_doc,
        search: search.clone(),
        effort_sep,
        effort_view,
        key_monitor: None,
        on_select: Rc::new(on_select),
    }));

    rebuild_all(mtm, true);
    popover.showRelativeToRect_ofView_preferredEdge(anchor.bounds(), anchor, edge);
    if !popover.isShown() {
        close();
        return;
    }

    // Install local key monitor only after the popover is actually shown, and scope
    // it strictly to events targeting the popover's own window.
    let block = block2::RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
        let ev = unsafe { event.as_ref() };
        if handle_key(ev) {
            std::ptr::null_mut()
        } else {
            event.as_ptr()
        }
    });
    let key_monitor = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) };
    STATE.with_borrow_mut(|slot| {
        if let Some(st) = slot.as_mut() {
            st.key_monitor = key_monitor;
        }
    });

    if let Some(win) = search.window() {
        win.makeFirstResponder(Some(&search));
    }
}

fn handle_key(event: &NSEvent) -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    // Only intercept key events directed at the picker popover's own window so
    // summoning the non-activating launcher panel or using another window is never hijacked.
    let in_popover = STATE.with_borrow(|slot| {
        let Some(st) = slot.as_ref() else { return false };
        let Some(pop_win) = st.search.window() else { return false };
        let Some(ev_win) = event.window(mtm) else { return false };
        std::ptr::eq(
            Retained::as_ptr(&pop_win) as *const (),
            Retained::as_ptr(&ev_win) as *const (),
        )
    });
    if !in_popover {
        return false;
    }
    let flags = event.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
    let keycode = event.keyCode();
    // Escape
    if keycode == 53 {
        close();
        return true;
    }
    // Down arrow (125) / Up arrow (126)
    if keycode == 125 || keycode == 126 {
        let delta: isize = if keycode == 125 { 1 } else { -1 };
        let moved = STATE.with_borrow_mut(|slot| {
            let Some(st) = slot.as_mut() else { return false };
            if st.visible_models.is_empty() {
                return false;
            }
            let len = st.visible_models.len() as isize;
            st.highlighted = (st.highlighted as isize + delta).clamp(0, len - 1) as usize;
            true
        });
        if moved {
            if let Some(mtm) = MainThreadMarker::new() {
                rebuild_models(mtm, false);
                rebuild_effort(mtm);
                rebuild_layout();
            }
        }
        return true;
    }
    // Return / Enter (36, 76)
    if keycode == 36 || keycode == 76 {
        let idx = STATE.with_borrow(|s| s.as_ref().map(|st| st.highlighted));
        if let Some(idx) = idx {
            on_model_clicked(idx, true);
            return true;
        }
    }
    // Command-1 through Command-9
    if flags == NSEventModifierFlags::Command {
        if let Some(chars) = event.charactersIgnoringModifiers() {
            let s = chars.to_string();
            if let Some(ch) = s.chars().next() {
                if ('1'..='9').contains(&ch) {
                    let idx = (ch as u8 - b'1') as usize;
                    let valid = STATE.with_borrow(|slot| {
                        slot.as_ref().is_some_and(|st| idx < st.visible_models.len())
                    });
                    if valid {
                        on_model_clicked(idx, true);
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn on_search_changed() {
    let changed = STATE.with_borrow_mut(|slot| {
        let Some(st) = slot.as_mut() else { return false };
        st.query = st.search.stringValue().to_string();
        st.highlighted = 0;
        true
    });
    if changed {
        if let Some(mtm) = MainThreadMarker::new() {
            rebuild_models(mtm, false);
            rebuild_effort(mtm);
            rebuild_layout();
        }
    }
}

fn on_rail_clicked(index: usize) {
    let available = STATE.with_borrow_mut(|slot| {
        let Some(st) = slot.as_mut() else { return false };
        let Some(provider) = st.rail_providers.get(index).cloned() else { return false };
        if !provider.is_empty() && !ask::is_provider_installed(&st.ask_cfg, &provider, &st.apple) {
            return false;
        }
        st.browsing_provider = provider;
        st.query.clear();
        st.highlighted = 0;
        st.search.setStringValue(&ns(""));
        true
    });
    if available {
        if let Some(mtm) = MainThreadMarker::new() {
            rebuild_all(mtm, true);
        }
    }
}

fn on_model_clicked(index: usize, close_after: bool) {
    let committed = STATE.with_borrow_mut(|slot| {
        let Some(st) = slot.as_mut() else { return None };
        let entry = st.visible_models.get(index)?.clone();
        let next = if entry.is_special_inherit {
            Selection {
                provider: String::new(),
                model: String::new(),
                effort: String::new(),
            }
        } else {
            let same_provider = st.selected.provider.eq_ignore_ascii_case(&st.browsing_provider);
            let supported = ask::effort_options_for(&st.browsing_provider, &entry.id);
            let effort_valid = same_provider
                && !st.selected.effort.is_empty()
                && supported.iter().any(|e| {
                    e.id.eq_ignore_ascii_case(&st.selected.effort)
                        || (st.selected.effort.eq_ignore_ascii_case("extra") && e.id.eq_ignore_ascii_case("xhigh"))
                });
            Selection {
                provider: st.browsing_provider.clone(),
                model: entry.id,
                effort: if effort_valid { st.selected.effort.clone() } else { String::new() },
            }
        };
        st.selected = next.clone();
        Some((st.on_select.clone(), next))
    });
    if let Some((cb, next)) = committed {
        // Invoke callback outside the STATE borrow so re-entrant closes cannot panic.
        cb(next);
        if close_after {
            close();
        } else if let Some(mtm) = MainThreadMarker::new() {
            rebuild_all(mtm, false);
        }
    }
}

fn on_effort_clicked(index: usize) {
    let committed = STATE.with_borrow_mut(|slot| {
        let Some(st) = slot.as_mut() else { return None };
        let eff = st.visible_efforts.get(index)?.clone();
        if !ask::supports_effort(&st.browsing_provider) {
            return None;
        }
        let model = st
            .visible_models
            .get(st.highlighted)
            .filter(|m| !m.is_special_inherit)
            .map(|m| m.id.clone())
            .or_else(|| {
                st.selected
                    .provider
                    .eq_ignore_ascii_case(&st.browsing_provider)
                    .then(|| st.selected.model.clone())
            })
            .unwrap_or_default();
        let next = Selection {
            provider: st.browsing_provider.clone(),
            model,
            effort: eff.id,
        };
        st.selected = next.clone();
        Some((st.on_select.clone(), next))
    });
    if let Some((cb, next)) = committed {
        cb(next);
        if let Some(mtm) = MainThreadMarker::new() {
            rebuild_all(mtm, false);
        }
    }
}

fn rebuild_all(mtm: MainThreadMarker, sync_highlight_to_selected: bool) {
    rebuild_rail(mtm);
    rebuild_models(mtm, sync_highlight_to_selected);
    rebuild_effort(mtm);
    rebuild_layout();
}

fn rebuild_layout() {
    STATE.with_borrow(|slot| {
        let Some(st) = slot.as_ref() else { return };
        let show_effort = !st.visible_efforts.is_empty();
        let width = if show_effort {
            RAIL_W + MODELS_W + EFFORT_W
        } else {
            RAIL_W + MODELS_W
        };
        st.effort_sep.setHidden(!show_effort);
        st.effort_view.setHidden(!show_effort);
        st.root.setFrameSize(NSSize::new(width, POPOVER_H));
        st.popover.setContentSize(NSSize::new(width, POPOVER_H));
    });
}

fn rebuild_rail(mtm: MainThreadMarker) {
    let tgt = target(mtm);
    let tgt_obj: &AnyObject = &tgt;
    STATE.with_borrow(|slot| {
        let Some(st) = slot.as_ref() else { return };
        for sub in st.rail_view.subviews().iter() {
            sub.removeFromSuperview();
        }
        let rail_h = (10.0 + st.rail_providers.len() as f64 * 40.0 + 6.0).max(POPOVER_H);
        st.rail_view.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(RAIL_W, rail_h)));
        let mut y = 10.0;
        let mut active_rect = NSRect::ZERO;
        for (i, id) in st.rail_providers.iter().enumerate() {
            let active = st.browsing_provider.eq_ignore_ascii_case(id);
            let available = id.is_empty() || ask::is_provider_installed(&st.ask_cfg, id, &st.apple);

            let btn_frame = NSRect::new(NSPoint::new(7.0, rail_h - y - 34.0), NSSize::new(34.0, 34.0));
            if active {
                active_rect = btn_frame;
                let bg = rounded_box(8.0, mtm);
                bg.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.11));
                bg.setFrame(btn_frame);
                st.rail_view.addSubview(&bg);

                let bar = rounded_box(1.5, mtm);
                bar.setFillColor(&NSColor::controlAccentColor());
                bar.setFrame(NSRect::new(NSPoint::new(RAIL_W - 3.0, rail_h - y - 28.0), NSSize::new(3.0, 22.0)));
                st.rail_view.addSubview(&bar);
            }

            let btn = NSButton::new(mtm);
            btn.setBordered(false);
            btn.setTag(i as NSInteger);
            btn.setEnabled(available);
            btn.setAlphaValue(if available { 1.0 } else { 0.34 });
            btn.setFrame(btn_frame);

            if id.is_empty() {
                if let Some(img) = symbol("star.fill", 14.0) {
                    btn.setImage(Some(&img));
                    btn.setTitle(&ns(""));
                    btn.setContentTintColor(Some(&*if active {
                        NSColor::controlAccentColor()
                    } else {
                        NSColor::labelColor()
                    }));
                } else {
                    btn.setTitle(&ns("★"));
                }
                let tip = match st.scope {
                    ask::Scope::Ask => "Auto (Follow Priority)",
                    ask::Scope::Scripts => "Same as Ask",
                };
                btn.setToolTip(Some(&ns(tip)));
            } else if id == apple_ai::PROVIDER_ID {
                let sym = symbol("apple.intelligence", 15.0).or_else(|| symbol("sparkles", 15.0));
                if let Some(img) = sym {
                    btn.setImage(Some(&img));
                    btn.setTitle(&ns(""));
                    btn.setContentTintColor(Some(&*if active {
                        NSColor::controlAccentColor()
                    } else {
                        NSColor::labelColor()
                    }));
                } else {
                    btn.setTitle(&ns("AI"));
                }
                let tip = if available {
                    "Apple Intelligence — Ready on-device".to_string()
                } else {
                    format!("Apple Intelligence — {}", st.apple.summary())
                };
                btn.setToolTip(Some(&ns(&tip)));
            } else {
                btn.setTitle(&ns(&ask::provider_monogram(id)));
                btn.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, unsafe { NSFontWeightSemibold })));
                let tip = if available {
                    ask::provider_display_name(id)
                } else {
                    format!("{} — Not installed", ask::provider_display_name(id))
                };
                btn.setToolTip(Some(&ns(&tip)));
            }

            unsafe {
                btn.setTarget(Some(tgt_obj));
                btn.setAction(Some(sel!(railClicked:)));
            }
            st.rail_view.addSubview(&btn);
            y += 40.0;
        }
        if active_rect.size.height > 0.0 {
            st.rail_view.scrollRectToVisible(active_rect);
        } else {
            let _ = &st.rail_scroll;
            st.rail_view.scrollPoint(NSPoint::new(0.0, rail_h));
        }
    });
}

fn rebuild_models(mtm: MainThreadMarker, sync_highlight_to_selected: bool) {
    let tgt = target(mtm);
    let tgt_obj: &AnyObject = &tgt;
    STATE.with_borrow_mut(|slot| {
        let Some(st) = slot.as_mut() else { return };
        let q = st.query.trim().to_lowercase();

        let mut entries: Vec<ModelEntry> = Vec::new();
        if st.browsing_provider.is_empty() {
            let label = match st.scope {
                ask::Scope::Ask => {
                    let top = ask::effective_priority(&st.ask_cfg, &st.apple)
                        .into_iter()
                        .next()
                        .map(|id| ask::provider_display_name(&id))
                        .unwrap_or_else(|| "None installed".to_string());
                    format!("Auto · Follow Priority ({top})")
                }
                ask::Scope::Scripts => {
                    let target_name = ask::resolve(&st.ask_cfg, ask::Scope::Ask, None)
                        .map(|r| r.display_label())
                        .unwrap_or_else(|_| "Ask default".to_string());
                    format!("Same as Ask ({target_name})")
                }
            };
            entries.push(ModelEntry { id: String::new(), label, is_special_inherit: true });
        } else {
            let mut base: Vec<ModelEntry> = ask::models_for(&st.browsing_provider)
                .into_iter()
                .map(|m| ModelEntry {
                    id: m.id,
                    label: m.label,
                    is_special_inherit: false,
                })
                .collect();
            // Include the saved custom model ID if it isn't in the curated list.
            if st.selected.provider.eq_ignore_ascii_case(&st.browsing_provider)
                && !st.selected.model.is_empty()
                && !base.iter().any(|m| m.id.eq_ignore_ascii_case(&st.selected.model))
            {
                base.push(ModelEntry {
                    id: st.selected.model.clone(),
                    label: st.selected.model.clone(),
                    is_special_inherit: false,
                });
            }
            entries = base
                .into_iter()
                .filter(|m| {
                    q.is_empty()
                        || m.label.to_lowercase().contains(&q)
                        || m.id.to_lowercase().contains(&q)
                })
                .collect();
            // Custom model ID fallback when search doesn't match a curated option.
            if entries.is_empty() && !q.is_empty() && st.browsing_provider != apple_ai::PROVIDER_ID {
                let raw = st.query.trim().to_string();
                entries.push(ModelEntry {
                    id: raw.clone(),
                    label: format!("Use “{raw}”"),
                    is_special_inherit: false,
                });
            }
        }

        if sync_highlight_to_selected && st.selected.provider.eq_ignore_ascii_case(&st.browsing_provider) {
            if let Some(pos) = entries
                .iter()
                .position(|m| !m.is_special_inherit && m.id.eq_ignore_ascii_case(&st.selected.model))
            {
                st.highlighted = pos;
            }
        }
        if st.highlighted >= entries.len() {
            st.highlighted = entries.len().saturating_sub(1);
        }
        st.visible_models = entries;

        for sub in st.models_doc.subviews().iter() {
            sub.removeFromSuperview();
        }
        let content_w = st.models_scroll.contentSize().width;
        let width = if content_w > 1.0 { content_w } else { MODELS_W - 14.0 };
        let total_h = (st.visible_models.len() as f64 * (ROW_H + 3.0) + 6.0)
            .max(st.models_scroll.contentSize().height);
        st.models_doc.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(width, total_h)));

        let mut hl_rect = NSRect::ZERO;
        for (i, entry) in st.visible_models.iter().enumerate() {
            let y_top = 3.0 + i as f64 * (ROW_H + 3.0);
            let frame = NSRect::new(NSPoint::new(2.0, total_h - y_top - ROW_H), NSSize::new(width - 4.0, ROW_H));
            if i == st.highlighted {
                hl_rect = frame;
            }

            let is_checked = if entry.is_special_inherit {
                st.selected.provider.is_empty()
            } else {
                st.selected.provider.eq_ignore_ascii_case(&st.browsing_provider)
                    && st.selected.model.eq_ignore_ascii_case(&entry.id)
            };
            let is_hl = i == st.highlighted;

            if is_hl || is_checked {
                let bg = rounded_box(6.0, mtm);
                let alpha = if is_hl { 0.13 } else { 0.06 };
                bg.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(alpha));
                bg.setFrame(frame);
                st.models_doc.addSubview(&bg);
            }

            let title_text = if is_checked {
                format!("{}  ✓", entry.label)
            } else {
                entry.label.clone()
            };
            let lbl = label(&title_text, 12.5, false, mtm);
            if is_checked {
                lbl.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, unsafe { NSFontWeightMedium })));
            }
            lbl.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            lbl.setFrame(NSRect::new(
                NSPoint::new(frame.origin.x + 8.0, frame.origin.y + 5.0),
                NSSize::new(frame.size.width - 44.0, 17.0),
            ));
            st.models_doc.addSubview(&lbl);

            if i < 9 {
                let badge_bg = rounded_box(4.0, mtm);
                badge_bg.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.08));
                badge_bg.setFrame(NSRect::new(
                    NSPoint::new(frame.origin.x + frame.size.width - 30.0, frame.origin.y + 5.0),
                    NSSize::new(24.0, 17.0),
                ));
                st.models_doc.addSubview(&badge_bg);

                let kbd = label(&format!("⌘{}", i + 1), 10.0, true, mtm);
                kbd.setAlignment(NSTextAlignment::Center);
                kbd.setFrame(NSRect::new(
                    NSPoint::new(frame.origin.x + frame.size.width - 30.0, frame.origin.y + 6.0),
                    NSSize::new(24.0, 14.0),
                ));
                st.models_doc.addSubview(&kbd);
            }

            let hit = NSButton::new(mtm);
            hit.setTitle(&ns(""));
            hit.setBordered(false);
            hit.setTransparent(true);
            hit.setTag(i as NSInteger);
            hit.setFrame(frame);
            unsafe {
                hit.setTarget(Some(tgt_obj));
                hit.setAction(Some(sel!(modelClicked:)));
            }
            st.models_doc.addSubview(&hit);
        }
        if hl_rect.size.height > 0.0 {
            st.models_doc.scrollRectToVisible(hl_rect);
        } else {
            st.models_doc.scrollPoint(NSPoint::new(0.0, total_h));
        }
    });
}

fn rebuild_effort(mtm: MainThreadMarker) {
    let tgt = target(mtm);
    let tgt_obj: &AnyObject = &tgt;
    STATE.with_borrow_mut(|slot| {
        let Some(st) = slot.as_mut() else { return };
        for sub in st.effort_view.subviews().iter() {
            sub.removeFromSuperview();
        }
        // Inspect the highlighted model (which initializes to the active model when opening
        // on the selected provider) so Up/Down arrowing previews each model's real thinking levels.
        let (active_model_id, active_model_label) =
            if let Some(entry) = st.visible_models.get(st.highlighted).filter(|m| !m.is_special_inherit) {
                (entry.id.clone(), entry.label.clone())
            } else if st.selected.provider.eq_ignore_ascii_case(&st.browsing_provider) {
                let lbl = if st.selected.model.is_empty() {
                    "Default".to_string()
                } else {
                    ask::model_display_label(&st.browsing_provider, &st.selected.model)
                };
                (st.selected.model.clone(), lbl)
            } else {
                (String::new(), String::new())
            };

        st.visible_efforts = ask::effort_options_for(&st.browsing_provider, &active_model_id);
        if st.visible_efforts.is_empty() {
            return;
        }
        let w = EFFORT_W - 1.0;
        let hdr = label("Thinking", 11.0, true, mtm);
        hdr.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, unsafe { NSFontWeightSemibold })));
        hdr.setFrame(NSRect::new(NSPoint::new(10.0, POPOVER_H - 28.0), NSSize::new(56.0, 15.0)));
        st.effort_view.addSubview(&hdr);

        if !active_model_label.is_empty() {
            let mname = label(&active_model_label, 10.5, true, mtm);
            mname.setAlignment(NSTextAlignment::Right);
            mname.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            mname.setFrame(NSRect::new(NSPoint::new(66.0, POPOVER_H - 28.0), NSSize::new(w - 76.0, 15.0)));
            st.effort_view.addSubview(&mname);
        }

        let current_effort = if st.selected.provider.eq_ignore_ascii_case(&st.browsing_provider) {
            st.selected.effort.as_str()
        } else {
            ""
        };

        for (i, opt) in st.visible_efforts.iter().enumerate() {
            let y_top = 38.0 + i as f64 * (ROW_H + 3.0);
            let frame = NSRect::new(NSPoint::new(6.0, POPOVER_H - y_top - ROW_H), NSSize::new(w - 12.0, ROW_H));
            let active = current_effort.eq_ignore_ascii_case(&opt.id)
                || (current_effort.eq_ignore_ascii_case("extra") && opt.id.eq_ignore_ascii_case("xhigh"));

            if active {
                let bg = rounded_box(6.0, mtm);
                bg.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.11));
                bg.setFrame(frame);
                st.effort_view.addSubview(&bg);
            }

            let lbl = label(&opt.label, 12.5, false, mtm);
            if active {
                lbl.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, unsafe { NSFontWeightMedium })));
            }
            lbl.setFrame(NSRect::new(
                NSPoint::new(frame.origin.x + 8.0, frame.origin.y + 5.0),
                NSSize::new(frame.size.width - 28.0, 17.0),
            ));
            st.effort_view.addSubview(&lbl);

            if active {
                let check = label("✓", 12.0, false, mtm);
                check.setAlignment(NSTextAlignment::Right);
                check.setTextColor(Some(&NSColor::controlAccentColor()));
                check.setFrame(NSRect::new(
                    NSPoint::new(frame.origin.x + frame.size.width - 24.0, frame.origin.y + 5.0),
                    NSSize::new(16.0, 17.0),
                ));
                st.effort_view.addSubview(&check);
            }

            let hit = NSButton::new(mtm);
            hit.setTitle(&ns(""));
            hit.setBordered(false);
            hit.setTransparent(true);
            hit.setTag(i as NSInteger);
            hit.setFrame(frame);
            unsafe {
                hit.setTarget(Some(tgt_obj));
                hit.setAction(Some(sel!(effortClicked:)));
            }
            st.effort_view.addSubview(&hit);
        }
    });
}
