//! A UI Automation client in the driver's process: what Narrator or NVDA would see of the app's
//! window (spec §8.5), checked without a screen reader.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationElement2,
    IUIAutomationEventHandler, IUIAutomationEventHandler_Impl, IUIAutomationTextPattern,
    IUIAutomationTextRange, IUIAutomationTreeWalker, IUIAutomationValuePattern,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TreeScope_Subtree,
    UIA_AutomationIdPropertyId, UIA_EVENT_ID, UIA_LiveRegionChangedEventId,
    UIA_LiveSettingPropertyId, UIA_NamePropertyId, UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::core::Interface as _;

/// Nodes visited at most when dumping a tree.
const MAX_NODES: usize = 300;

pub(crate) struct Uia {
    automation: IUIAutomation,
}

fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50004 => "Edit",
        50020 => "Text",
        50025 => "Custom",
        50026 => "Group",
        50030 => "Document",
        50032 => "Window",
        50033 => "Pane",
        50037 => "TitleBar",
        _ => "Other",
    }
}

impl Uia {
    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: joins this thread to the multithreaded apartment, as UI Automation clients
        // that receive events should; a second call on the thread is harmless.
        let initialised = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if initialised.is_err() {
            return Err(format!("CoInitializeEx: {initialised:?}"));
        }
        // SAFETY: creates the in-process UI Automation client object.
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|error| format!("CUIAutomation: {error}"))?;
        Ok(Self { automation })
    }

    pub(crate) fn root(&self, hwnd: HWND) -> Result<IUIAutomationElement, String> {
        // SAFETY: a COM call with a window handle; UI Automation validates it.
        unsafe { self.automation.ElementFromHandle(hwnd) }.map_err(|error| error.to_string())
    }

    /// The window's tree in the raw view, depth first.
    pub(crate) fn dump(&self, hwnd: HWND) -> Result<Vec<Value>, String> {
        let root = self.root(hwnd)?;
        // SAFETY: a COM call on a valid interface.
        let walker =
            unsafe { self.automation.RawViewWalker() }.map_err(|error| error.to_string())?;
        let mut nodes = Vec::new();
        walk(&walker, &root, 0, &mut nodes);
        Ok(nodes)
    }

    /// The first element under the window whose control type is one of `types` (the text area
    /// of a reference application: Edit for the classic control, Document for RichEdit).
    pub(crate) fn first_of_type(&self, hwnd: HWND, types: &[i32]) -> Option<IUIAutomationElement> {
        let root = self.root(hwnd).ok()?;
        // SAFETY: a COM call on a valid interface.
        let walker = unsafe { self.automation.RawViewWalker() }.ok()?;
        let mut stack = vec![root];
        let mut visited = 0;
        while let Some(element) = stack.pop() {
            visited += 1;
            if visited > MAX_NODES {
                return None;
            }
            // SAFETY: property read on a valid element.
            let control = unsafe { element.CurrentControlType() }.map(|id| id.0).ok();
            if control.is_some_and(|control| types.contains(&control)) {
                return Some(element);
            }
            // SAFETY: COM calls on valid interfaces.
            let mut child = unsafe { walker.GetFirstChildElement(&element) }.ok();
            while let Some(current) = child {
                // SAFETY: as above.
                child = unsafe { walker.GetNextSiblingElement(&current) }.ok();
                stack.push(current);
            }
        }
        None
    }

    /// The first element under the window with this UIA AutomationId.
    pub(crate) fn find(&self, hwnd: HWND, automation_id: &str) -> Option<IUIAutomationElement> {
        let root = self.root(hwnd).ok()?;
        // SAFETY: a COM call on a valid interface.
        let walker = unsafe { self.automation.RawViewWalker() }.ok()?;
        let mut stack = vec![root];
        let mut visited = 0;
        while let Some(element) = stack.pop() {
            visited += 1;
            if visited > MAX_NODES {
                return None;
            }
            // SAFETY: property read on a valid element.
            let id = unsafe { element.CurrentAutomationId() }.map(|id| id.to_string()).ok();
            if id.as_deref() == Some(automation_id) {
                return Some(element);
            }
            // SAFETY: COM calls on valid interfaces.
            let mut child = unsafe { walker.GetFirstChildElement(&element) }.ok();
            while let Some(current) = child {
                // SAFETY: as above.
                child = unsafe { walker.GetNextSiblingElement(&current) }.ok();
                stack.push(current);
            }
        }
        None
    }

    /// Value pattern, Text pattern (document text, selections with character offsets).
    pub(crate) fn text_state(&self, element: &IUIAutomationElement) -> Value {
        // SAFETY: pattern queries and reads on a valid element; failures become nulls.
        unsafe {
            let value = element
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()
                .and_then(|pattern| pattern.CurrentValue().ok())
                .map(|value| value.to_string());
            let Ok(text) =
                element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            else {
                return json!({"value": value, "text_pattern": false});
            };
            let document = text.DocumentRange().ok();
            let document_text =
                document.as_ref().and_then(|range| range.GetText(-1).ok()).map(|t| t.to_string());
            let mut selections = Vec::new();
            if let (Some(document), Ok(array)) = (document.as_ref(), text.GetSelection()) {
                for index in 0..array.Length().unwrap_or(0) {
                    let Ok(range) = array.GetElement(index) else {
                        continue;
                    };
                    let selected = range.GetText(-1).map(|t| t.to_string()).unwrap_or_default();
                    let start = offset_of(document, &range);
                    selections.push(json!({
                        "start": start,
                        "end": start.map(|start| start + selected.chars().count()),
                        "text": selected,
                    }));
                }
            }
            json!({
                "value": value,
                "text_pattern": true,
                "document": document_text,
                "selections": selections,
            })
        }
    }

    /// Starts listening for `LiveRegionChanged` anywhere in the window.
    pub(crate) fn watch_live_regions(&self, hwnd: HWND) -> Result<LiveWatch, String> {
        let root = self.root(hwnd)?;
        let events = Arc::new(Mutex::new(Vec::new()));
        let start = Instant::now();
        let handler: IUIAutomationEventHandler =
            LiveRegionHandler { events: events.clone(), start }.into();
        // SAFETY: COM calls on valid interfaces; the handler stays registered until
        // `LiveWatch` is dropped.
        unsafe {
            let cache = self.automation.CreateCacheRequest().map_err(|error| error.to_string())?;
            for property in
                [UIA_NamePropertyId, UIA_LiveSettingPropertyId, UIA_AutomationIdPropertyId]
            {
                cache.AddProperty(property).map_err(|error| error.to_string())?;
            }
            self.automation
                .AddAutomationEventHandler(
                    UIA_LiveRegionChangedEventId,
                    &root,
                    TreeScope_Subtree,
                    &cache,
                    &handler,
                )
                .map_err(|error| error.to_string())?;
        }
        Ok(LiveWatch { automation: self.automation.clone(), events, start })
    }
}

fn walk(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    depth: usize,
    nodes: &mut Vec<Value>,
) {
    if nodes.len() >= MAX_NODES || depth > 16 {
        return;
    }
    let mut node = describe(element);
    node["depth"] = json!(depth);
    nodes.push(node);
    // SAFETY: COM calls on valid interfaces; a missing child or sibling is an error result.
    let mut child = unsafe { walker.GetFirstChildElement(element) }.ok();
    while let Some(current) = child {
        walk(walker, &current, depth + 1, nodes);
        // SAFETY: as above.
        child = unsafe { walker.GetNextSiblingElement(&current) }.ok();
    }
}

/// Number of characters from the start of `document` to the start of `range`.
fn offset_of(document: &IUIAutomationTextRange, range: &IUIAutomationTextRange) -> Option<usize> {
    // SAFETY: COM calls on valid ranges; the probe is a clone, the document range is unchanged.
    unsafe {
        let probe = document.Clone().ok()?;
        probe
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                range,
                TextPatternRangeEndpoint_Start,
            )
            .ok()?;
        Some(probe.GetText(-1).ok()?.to_string().chars().count())
    }
}

/// One element as JSON: control type, name, AutomationId, bounds, focus, live setting, patterns.
pub(crate) fn describe(element: &IUIAutomationElement) -> Value {
    // SAFETY: property reads on a valid element; each failure is reported as null.
    unsafe {
        let control = element.CurrentControlType().map(|id| id.0).ok();
        let live = element
            .cast::<IUIAutomationElement2>()
            .ok()
            .and_then(|element| element.CurrentLiveSetting().ok())
            .map(|setting| setting.0);
        let value = element
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()
            .and_then(|pattern| pattern.CurrentValue().ok())
            .map(|value| value.to_string());
        let text_pattern =
            element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).is_ok();
        json!({
            "control_type": control,
            "control": control.map(control_type_name),
            "name": element.CurrentName().map(|name| name.to_string()).ok(),
            "automation_id": element.CurrentAutomationId().map(|id| id.to_string()).ok(),
            "class": element.CurrentClassName().map(|class| class.to_string()).ok(),
            "rect": element.CurrentBoundingRectangle().ok().map(|r| [r.left, r.top, r.right, r.bottom]),
            "focused": element.CurrentHasKeyboardFocus().ok().map(|b| b.as_bool()),
            "focusable": element.CurrentIsKeyboardFocusable().ok().map(|b| b.as_bool()),
            "live_setting": live,
            "value": value,
            "text_pattern": text_pattern,
        })
    }
}

/// Registered `LiveRegionChanged` handler; unregistered when dropped.
pub(crate) struct LiveWatch {
    automation: IUIAutomation,
    events: Arc<Mutex<Vec<Value>>>,
    start: Instant,
}

impl LiveWatch {
    /// Events received so far, each with milliseconds since the watch started.
    pub(crate) fn events(&self) -> Vec<Value> {
        self.events.lock().map(|events| events.clone()).unwrap_or_default()
    }

    /// Milliseconds since the watch started.
    pub(crate) fn elapsed_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
}

impl Drop for LiveWatch {
    fn drop(&mut self) {
        // SAFETY: a COM call on a valid interface.
        let _ = unsafe { self.automation.RemoveAllEventHandlers() };
    }
}

/// Name, live setting, and AutomationId cached with an event (see the cache request).
fn cached(element: &IUIAutomationElement) -> (Option<String>, Option<i32>, Option<String>) {
    // SAFETY: reads of cached properties of a valid element.
    unsafe {
        (
            element.CachedName().map(|name| name.to_string()).ok(),
            element
                .cast::<IUIAutomationElement2>()
                .ok()
                .and_then(|element| element.CachedLiveSetting().ok())
                .map(|setting| setting.0),
            element.CachedAutomationId().map(|id| id.to_string()).ok(),
        )
    }
}

#[windows_core::implement(IUIAutomationEventHandler)]
struct LiveRegionHandler {
    events: Arc<Mutex<Vec<Value>>>,
    start: Instant,
}

impl IUIAutomationEventHandler_Impl for LiveRegionHandler_Impl {
    fn HandleAutomationEvent(
        &self,
        sender: windows_core::Ref<IUIAutomationElement>,
        eventid: UIA_EVENT_ID,
    ) -> windows_core::Result<()> {
        let millis = self.start.elapsed().as_secs_f64() * 1000.0;
        let (name, live, id) = sender.as_ref().map(cached).unwrap_or_default();
        if let Ok(mut events) = self.events.lock() {
            events.push(json!({
                "t_ms": (millis * 10.0).round() / 10.0,
                "event": eventid.0,
                "name": name,
                "live_setting": live,
                "automation_id": id,
            }));
        }
        Ok(())
    }
}
