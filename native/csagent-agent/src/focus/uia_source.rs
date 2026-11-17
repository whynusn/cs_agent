//! UIA event bridge and bounded selected-row probes for Qianniu.

#[cfg(windows)]
use std::collections::HashSet;
#[cfg(windows)]
use std::sync::{Arc, Mutex};

#[cfg(windows)]
use crate::config::AgentConfig;
#[cfg(windows)]
use crate::overlay::OverlayState;
#[cfg(windows)]
use crate::store::Store;

#[cfg(windows)]
use super::render::render_focus_with_reset;
#[cfg(windows)]
use super::resolve::{resolve_observation, resolve_observation_assist};
#[cfg(windows)]
use super::*;

/// Check whether the foreground window belongs to a configured focus process.
/// This keeps the optional UIA assist idle while the user works elsewhere.
#[cfg(windows)]
pub(super) fn qianniu_foreground(config: &AgentConfig) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() {
            return false;
        }
        let mut process_id = 0u32;
        GetWindowThreadProcessId(window, Some(&mut process_id));
        process_id != 0 && target_pids(&config.focus_process_names).contains(&process_id)
    }
}

#[cfg(windows)]
use windows::core::implement;

/// UIA events are used as triggers for a bounded selected-row scan. This is
/// more reliable than trying to extract the conversation solely from the event
/// sender: CEF may raise focus/structure events even when it does not expose a
/// complete selection provider on the exact row.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UiaEventKind {
    ElementSelected,
    IsSelectedChanged,
    StructureChanged,
    FocusChanged,
}

#[cfg(windows)]
impl UiaEventKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::ElementSelected => "element-selected",
            Self::IsSelectedChanged => "is-selected-changed",
            Self::StructureChanged => "structure-changed",
            Self::FocusChanged => "focus-changed",
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Clone)]
pub(super) struct UiaEventSignal {
    kind: UiaEventKind,
    at_millis: u64,
}

#[cfg(windows)]
pub(super) struct UiaEventBridge {
    pub(super) sender: std::sync::Mutex<std::sync::mpsc::Sender<FocusTrigger>>,
}

#[cfg(windows)]
impl UiaEventBridge {
    fn signal(&self, kind: UiaEventKind) {
        if let Ok(sender) = self.sender.lock() {
            let _ = sender.send(FocusTrigger::Uia(UiaEventSignal {
                kind,
                at_millis: unix_millis_now(),
            }));
        }
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationEventHandler)]
struct UiaAutomationEventHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationEventHandler_Impl
    for UiaAutomationEventHandler_Impl
{
    fn HandleAutomationEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
        eventid: windows::Win32::UI::Accessibility::UIA_EVENT_ID,
    ) -> windows::core::Result<()> {
        if eventid == windows::Win32::UI::Accessibility::UIA_SelectionItem_ElementSelectedEventId {
            self.bridge.signal(UiaEventKind::ElementSelected);
        }
        Ok(())
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationPropertyChangedEventHandler)]
struct UiaPropertyChangedHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationPropertyChangedEventHandler_Impl
    for UiaPropertyChangedHandler_Impl
{
    fn HandlePropertyChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
        propertyid: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
        _newvalue: &windows::Win32::System::Variant::VARIANT,
    ) -> windows::core::Result<()> {
        if propertyid == windows::Win32::UI::Accessibility::UIA_SelectionItemIsSelectedPropertyId {
            self.bridge.signal(UiaEventKind::IsSelectedChanged);
        }
        Ok(())
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationStructureChangedEventHandler)]
struct UiaStructureChangedHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationStructureChangedEventHandler_Impl
    for UiaStructureChangedHandler_Impl
{
    fn HandleStructureChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
        _changetype: windows::Win32::UI::Accessibility::StructureChangeType,
        _runtimeid: *const windows::Win32::System::Com::SAFEARRAY,
    ) -> windows::core::Result<()> {
        self.bridge.signal(UiaEventKind::StructureChanged);
        Ok(())
    }
}

#[cfg(windows)]
#[implement(windows::Win32::UI::Accessibility::IUIAutomationFocusChangedEventHandler)]
struct UiaFocusChangedHandler {
    bridge: Arc<UiaEventBridge>,
}

#[cfg(windows)]
impl windows::Win32::UI::Accessibility::IUIAutomationFocusChangedEventHandler_Impl
    for UiaFocusChangedHandler_Impl
{
    fn HandleFocusChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, windows::Win32::UI::Accessibility::IUIAutomationElement>,
    ) -> windows::core::Result<()> {
        self.bridge.signal(UiaEventKind::FocusChanged);
        Ok(())
    }
}

/// Subscribe to selection, property, structure, and focus events. The cache
/// request is `None` because the handler only signals; the watcher performs
/// its own bounded read of the current selected row.
#[cfg(windows)]
unsafe fn subscribe_uia_events(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    window: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    bridge: Arc<UiaEventBridge>,
) -> Result<(), String> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationEventHandler, IUIAutomationFocusChangedEventHandler,
        IUIAutomationPropertyChangedEventHandler, IUIAutomationStructureChangedEventHandler,
        TreeScope_Subtree, UIA_SelectionItemIsSelectedPropertyId,
        UIA_SelectionItem_ElementSelectedEventId,
    };

    let selection_handler: IUIAutomationEventHandler = UiaAutomationEventHandler {
        bridge: bridge.clone(),
    }
    .into();
    automation
        .AddAutomationEventHandler(
            UIA_SelectionItem_ElementSelectedEventId,
            window,
            TreeScope_Subtree,
            None,
            &selection_handler,
        )
        .map_err(|error| format!("AddAutomationEventHandler failed: {error}"))?;

    let property_handler: IUIAutomationPropertyChangedEventHandler = UiaPropertyChangedHandler {
        bridge: bridge.clone(),
    }
    .into();
    automation
        .AddPropertyChangedEventHandlerNativeArray(
            window,
            TreeScope_Subtree,
            None,
            &property_handler,
            &[UIA_SelectionItemIsSelectedPropertyId],
        )
        .map_err(|error| format!("AddPropertyChangedEventHandler failed: {error}"))?;

    let structure_handler: IUIAutomationStructureChangedEventHandler = UiaStructureChangedHandler {
        bridge: bridge.clone(),
    }
    .into();
    automation
        .AddStructureChangedEventHandler(window, TreeScope_Subtree, None, &structure_handler)
        .map_err(|error| format!("AddStructureChangedEventHandler failed: {error}"))?;

    let focus_handler: IUIAutomationFocusChangedEventHandler =
        UiaFocusChangedHandler { bridge }.into();
    automation
        .AddFocusChangedEventHandler(None, &focus_handler)
        .map_err(|error| format!("AddFocusChangedEventHandler failed: {error}"))?;

    Ok(())
}

/// Dedicated STA thread for UIA event callbacks. COM event callbacks generally
/// require a message pump; this thread also refreshes subscriptions when the
/// Qianniu top-level window handle changes.
#[cfg(windows)]
pub(super) fn spawn_uia_event_listener(
    process_names: Vec<String>,
    bridge: Arc<UiaEventBridge>,
    status: Arc<Mutex<String>>,
) {
    std::thread::Builder::new()
        .name("csagent-uia-events".to_string())
        .spawn(move || {
            let result = unsafe { run_uia_event_listener(process_names, bridge, status.clone()) };
            if let Err(error) = result {
                if let Ok(mut status) = status.lock() {
                    *status = format!("failed: {error}");
                }
            }
        })
        .ok();
}

/// Dedicated UIA STA. A slow or blocked UIA call stays confined here; native
/// app.log events continue to be handled by the orchestrator.
#[cfg(windows)]
unsafe fn run_uia_event_listener(
    process_names: Vec<String>,
    bridge: Arc<UiaEventBridge>,
    status: Arc<Mutex<String>>,
) -> Result<(), String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    let set_status = |value: &str| {
        if let Ok(mut status) = status.lock() {
            if *status != value {
                *status = value.to_string();
            }
        }
    };

    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
        return Err("UIA event COM initialization failed".to_string());
    }
    let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        .map_err(|error| format!("UIA event automation creation failed: {error}"))?;

    let mut subscribed_handle: Option<usize> = None;
    let mut last_scan = std::time::Instant::now() - std::time::Duration::from_secs(1);
    set_status("starting");

    loop {
        if last_scan.elapsed() >= std::time::Duration::from_secs(1) {
            last_scan = std::time::Instant::now();
            let pids = target_pids(&process_names);
            let window = if pids.is_empty() {
                None
            } else {
                find_window(&automation, &pids).unwrap_or(None)
            };
            let handle = window
                .as_ref()
                .and_then(|element| element.CurrentNativeWindowHandle().ok())
                .map(|handle| handle.0 as usize);

            if handle != subscribed_handle {
                // UIA handlers are attached to a specific element. Refresh all
                // subscriptions when Qianniu recreates its top-level window.
                let _ = automation.RemoveAllEventHandlers();
                match window.as_ref() {
                    Some(window) => match subscribe_uia_events(&automation, window, bridge.clone())
                    {
                        Ok(()) => {
                            subscribed_handle = handle;
                            set_status(&format!(
                                "subscribed hwnd={:#x}",
                                handle.unwrap_or_default()
                            ));
                        }
                        Err(error) => {
                            subscribed_handle = None;
                            set_status(&format!("subscribe_failed: {error}"));
                        }
                    },
                    None => {
                        subscribed_handle = None;
                        set_status("window_not_found");
                    }
                }
            }
        }

        // Pump COM/UIA messages. PeekMessage keeps this thread responsive to
        // the periodic subscription refresh as well as incoming COM work.
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub(super) enum UiaScanOrigin {
    UiaEvent,
    TimerFallback,
    TimerPoll,
}

#[cfg(windows)]
impl UiaScanOrigin {
    fn as_str(self) -> &'static str {
        match self {
            Self::UiaEvent => "uia-event",
            Self::TimerFallback => "timer-fallback",
            Self::TimerPoll => "timer-poll",
        }
    }
}

/// A UIA probe request. The probe owns its own STA because a slow UIA tree
/// call must never block the authoritative native-log reader.
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub(super) struct UiaProbeRequest {
    pub(super) origin: UiaScanOrigin,
}

#[cfg(windows)]
pub(super) unsafe fn uia_probe_loop(
    context: FocusContext,
    receiver: std::sync::mpsc::Receiver<UiaProbeRequest>,
) {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    set_current_thread_priority_highest();
    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
        context
            .focus_state
            .record_trace("uia_probe_init_failed", "COM initialization failed");
        return;
    }
    let automation: Option<IUIAutomation> =
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
    if automation.is_none() {
        context
            .focus_state
            .record_trace("uia_probe_init_failed", "automation-unavailable");
        return;
    }
    let automation = automation.expect("checked above");
    let mut last_signature = String::new();

    while let Ok(request) = receiver.recv() {
        // Coalesce bursts such as structure-changed storms into one scan.
        let mut latest = request;
        while let Ok(next) = receiver.try_recv() {
            latest = next;
        }
        let native_log_active = context.focus_state.native_log_active();
        if native_log_active {
            if context.config.focus_uia_assist_interval_ms > 0
                && qianniu_foreground(&context.config)
            {
                poll_and_resolve_assist(
                    &automation,
                    &context.config,
                    &context.store,
                    &context.focus_state,
                    &context.overlay_state,
                    &mut last_signature,
                    latest.origin.as_str(),
                );
            }
        } else {
            poll_uia_primary(
                &automation,
                &context,
                &mut last_signature,
                latest.origin.as_str(),
            );
        }
    }
}

#[cfg(windows)]
pub(super) unsafe fn poll_uia_primary(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    context: &FocusContext,
    last_signature: &mut String,
    trigger: &'static str,
) {
    match poll_once(automation, &context.config) {
        Ok(Some(observation)) => {
            let signature = observation.signature();
            if signature != *last_signature {
                let initial = last_signature.is_empty();
                *last_signature = signature.clone();
                context.focus_state.record_trace(
                    "uia_observation_changed",
                    format!(
                        "trigger={trigger} interval_ms={} initial={initial} signature={signature}",
                        context.config.focus_poll_interval_ms
                    ),
                );
                resolve_observation(
                    &context.config,
                    &context.store,
                    &context.focus_state,
                    &context.overlay_state,
                    &observation,
                );
            }
        }
        Ok(None) => {
            if !last_signature.is_empty() {
                last_signature.clear();
                context.focus_state.record_trace(
                    "uia_selection_lost",
                    format!(
                        "trigger={trigger} interval_ms={}",
                        context.config.focus_poll_interval_ms
                    ),
                );
                context
                    .focus_state
                    .set_resolved(None, "UIA 未发现选中会话".to_string());
                render_focus_with_reset(
                    &context.store,
                    &context.overlay_state,
                    &context.focus_state,
                    None,
                    true,
                );
            }
        }
        Err(error) => {
            context
                .focus_state
                .set_resolved(None, format!("UIA 观察失败: {error}"));
            render_focus_with_reset(
                &context.store,
                &context.overlay_state,
                &context.focus_state,
                None,
                true,
            );
        }
    }
}

#[cfg(windows)]
pub(super) fn record_uia_signals(
    focus_state: &FocusState,
    signals: &[UiaEventSignal],
    counts: &mut [u64; 4],
    seen: &mut [bool; 4],
    last_summary: &mut std::time::Instant,
) {
    let index = |kind: UiaEventKind| match kind {
        UiaEventKind::ElementSelected => 0,
        UiaEventKind::IsSelectedChanged => 1,
        UiaEventKind::StructureChanged => 2,
        UiaEventKind::FocusChanged => 3,
    };
    let mut should_summarize = false;
    for signal in signals {
        let index = index(signal.kind);
        counts[index] = counts[index].saturating_add(1);
        if !seen[index] {
            seen[index] = true;
            should_summarize = true;
            focus_state.record_trace(
                "uia_event",
                format!(
                    "kind={} at_millis={} count={}",
                    signal.kind.as_str(),
                    signal.at_millis,
                    counts[index]
                ),
            );
        }
    }
    if should_summarize || last_summary.elapsed() >= std::time::Duration::from_secs(5) {
        *last_summary = std::time::Instant::now();
        focus_state.record_trace(
            "uia_event_counts",
            format!(
                "element_selected={} is_selected={} structure={} focus={}",
                counts[0], counts[1], counts[2], counts[3]
            ),
        );
    }
}

#[cfg(windows)]
pub(super) unsafe fn poll_and_resolve_assist(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    config: &AgentConfig,
    store: &Arc<Store>,
    focus_state: &Arc<FocusState>,
    overlay_state: &Arc<Mutex<OverlayState>>,
    last_signature: &mut String,
    origin: &str,
) {
    match poll_once(automation, config) {
        Ok(Some(observation)) => {
            let signature = observation.signature();
            if signature != *last_signature {
                *last_signature = signature.clone();
                focus_state.record_trace(
                    "uia_observation_changed",
                    format!(
                        "trigger=uia-assist origin={origin} interval_ms={} signature={signature}",
                        config.focus_uia_assist_interval_ms
                    ),
                );
                resolve_observation_assist(
                    config,
                    store,
                    focus_state,
                    overlay_state,
                    &observation,
                    origin,
                );
            }
        }
        Ok(None) => {
            // Do not clear focus from an assist miss.
        }
        Err(_) => {
            // Native log remains authoritative; ignore transient UIA errors.
        }
    }
}

#[cfg(windows)]
pub(super) unsafe fn poll_once(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    config: &AgentConfig,
) -> Result<Option<FocusObservation>, String> {
    use windows::core::Interface as _;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationSelectionItemPattern, IUIAutomationTreeWalker, UIA_SelectionItemPatternId,
    };

    let pids = target_pids(&config.focus_process_names);
    if pids.is_empty() {
        return Ok(None);
    }
    let window = find_window(automation, &pids)?;
    let Some(window) = window else {
        return Ok(None);
    };
    let true_condition = automation
        .CreateTrueCondition()
        .map_err(|error| error.to_string())?;
    let walker: IUIAutomationTreeWalker = automation
        .CreateTreeWalker(&true_condition)
        .map_err(|error| error.to_string())?;

    let mut stack = vec![window];
    let mut visited = 0usize;
    let mut best: Option<(FocusObservation, i64)> = None;
    while let Some(element) = stack.pop() {
        visited += 1;
        if visited > 900 {
            break;
        }

        // Descend first so list virtualization does not hide a newly selected
        // row behind a large subtree.
        if let Ok(child) = walker.GetFirstChildElement(&element) {
            let mut next = child.clone();
            stack.push(child);
            let mut guard = 0;
            while guard < 900 {
                guard += 1;
                match walker.GetNextSiblingElement(&next) {
                    Ok(sibling) => {
                        stack.push(sibling.clone());
                        next = sibling;
                    }
                    Err(_) => break,
                }
            }
        }

        let pattern = match element.GetCurrentPattern(UIA_SelectionItemPatternId) {
            Ok(pattern) => pattern,
            Err(_) => continue,
        };
        let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() else {
            continue;
        };
        let selected = selection
            .CurrentIsSelected()
            .map(|value| value.as_bool())
            .unwrap_or(false);
        if !selected {
            continue;
        }

        if let Some(observation) = describe_selected(automation, &walker, &element) {
            let score = rect_score(&observation.rectangle);
            if best
                .as_ref()
                .is_none_or(|(_, old_score)| score > *old_score)
            {
                best = Some((observation, score));
            }
        }
    }

    Ok(best.map(|(observation, _)| observation))
}

#[cfg(windows)]
pub(super) unsafe fn find_window(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    pids: &HashSet<u32>,
) -> Result<Option<windows::Win32::UI::Accessibility::IUIAutomationElement>, String> {
    use windows::Win32::UI::Accessibility::TreeScope_Children;

    let root = automation
        .GetRootElement()
        .map_err(|error| error.to_string())?;
    let condition = automation
        .CreateTrueCondition()
        .map_err(|error| error.to_string())?;
    let children = unsafe { root.FindAll(TreeScope_Children, &condition) }
        .map_err(|error| error.to_string())?;
    let count = unsafe { children.Length() }.unwrap_or(0).max(0) as usize;
    let mut best = None;
    let mut best_score = -1i64;
    for index in 0..count {
        let element =
            unsafe { children.GetElement(index as i32) }.map_err(|error| error.to_string())?;
        let pid = unsafe { element.CurrentProcessId() }.unwrap_or_default();
        if !pids.contains(&(pid as u32)) {
            continue;
        }
        let rect = unsafe { element.CurrentBoundingRectangle() }.unwrap_or_default();
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let mut score = i64::from(width) * i64::from(height);
        let class = unsafe { element.CurrentClassName() }
            .unwrap_or_default()
            .to_string();
        let name = unsafe { element.CurrentName() }
            .unwrap_or_default()
            .to_string();
        if class.contains("ToolSaveBits") {
            score /= 20;
        }
        if name.contains("悬浮条") {
            score /= 20;
        }
        if score > best_score {
            best_score = score;
            best = Some(element);
        }
    }
    Ok(best)
}

#[cfg(windows)]
pub(super) fn describe_selected(
    _automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> Option<FocusObservation> {
    use windows::core::Interface as _;
    use windows::Win32::UI::Accessibility::{IUIAutomationValuePattern, UIA_ValuePatternId};

    let selected_name = unsafe { element.CurrentName() }
        .unwrap_or_default()
        .to_string();
    let selected_value = unsafe { element.GetCurrentPattern(UIA_ValuePatternId) }
        .ok()
        .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>().ok())
        .and_then(|pattern| unsafe { pattern.CurrentValue() }.ok())
        .unwrap_or_default()
        .to_string();
    let automation_id = unsafe { element.CurrentAutomationId() }
        .unwrap_or_default()
        .to_string();
    let class_name = unsafe { element.CurrentClassName() }
        .unwrap_or_default()
        .to_string();
    let rectangle = unsafe { element.CurrentBoundingRectangle() }
        .map(|rect| format!("{},{},{},{}", rect.left, rect.top, rect.right, rect.bottom))
        .unwrap_or_default();

    let parent = unsafe { walker.GetParentElement(element) }.ok();
    let parent_name = parent
        .as_ref()
        .and_then(|parent| unsafe { parent.CurrentName() }.ok())
        .unwrap_or_default()
        .to_string();
    let parent_automation_id = parent
        .as_ref()
        .and_then(|parent| unsafe { parent.CurrentAutomationId() }.ok())
        .unwrap_or_default()
        .to_string();

    let mut recent_texts = Vec::new();
    push_text(&mut recent_texts, &selected_name);
    push_text(&mut recent_texts, &selected_value);
    push_text(&mut recent_texts, &parent_name);
    if let Some(parent) = parent {
        if let Ok(mut sibling) = unsafe { walker.GetFirstChildElement(&parent) } {
            let mut count = 0;
            loop {
                if count >= 12 {
                    break;
                }
                count += 1;
                let name = unsafe { sibling.CurrentName() }
                    .unwrap_or_default()
                    .to_string();
                push_text(&mut recent_texts, &name);
                match unsafe { walker.GetNextSiblingElement(&sibling) } {
                    Ok(next) => sibling = next,
                    Err(_) => break,
                }
            }
        }
    }

    Some(FocusObservation {
        selected_name,
        selected_value,
        automation_id,
        class_name,
        parent_name,
        parent_automation_id,
        rectangle,
        recent_texts,
    })
}

#[cfg(windows)]
pub(super) fn rect_score(rectangle: &str) -> i64 {
    let mut values = rectangle.split(',');
    let left = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let top = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let right = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let bottom = values
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    i64::from(right - left) * i64::from(bottom - top)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn push_text(target: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || target.iter().any(|existing| existing == value) {
        return;
    }
    target.push(value.to_string());
}

#[cfg(windows)]
pub(super) fn target_pids(process_names: &[String]) -> HashSet<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut result = HashSet::new();
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(value) => value,
        Err(_) => return result,
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let image = String::from_utf16_lossy(
                    entry
                        .szExeFile
                        .split(|value| *value == 0)
                        .next()
                        .unwrap_or(&[]),
                );
                let image = image.to_ascii_lowercase();
                if process_names.iter().any(|name| {
                    let name = name.trim().to_ascii_lowercase();
                    image == name || image == format!("{name}.exe")
                }) {
                    result.insert(entry.th32ProcessID);
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    result
}
