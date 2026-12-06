use super::{
    normalizer::normalize_snapshot, DesktopAction, DesktopActionResult,
    ScreenContextCollectionStatus, ScreenContextCollector, ScreenContextDiagnostics,
    ScreenContextSnapshot, UiContextRect, SCREEN_CONTEXT_SCHEMA_VERSION,
};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// The native collector has already spent up to 1250 ms before we reach this
// fallback. Keep the legacy bridge bounded so a problematic provider cannot
// turn one prompt into a multi-second UI freeze.
const LEGACY_FALLBACK_TIMEOUT: Duration = Duration::from_millis(1_900);
const COLLECTOR_VERSION: &str = "v7";

pub fn capture_foreground_window_handle() -> Option<isize> {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetForegroundWindow() -> isize;
        }

        let handle = unsafe { GetForegroundWindow() };
        return (handle != 0).then_some(handle);
    }

    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

pub fn capture_cursor_position() -> Option<super::ScreenContextPoint> {
    #[cfg(target_os = "windows")]
    {
        return super::windows_native_uia::capture_cursor_position();
    }

    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

pub fn capture_windows_ui_context(
    region: Option<UiContextRect>,
    allow_clipboard_selection: bool,
    target_window_handle: Option<isize>,
) -> Result<Option<ScreenContextSnapshot>, String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (region, allow_clipboard_selection, target_window_handle);
        return Ok(None);
    }

    #[cfg(target_os = "windows")]
    {
        let started_at = Instant::now();
        match super::windows_native_uia::capture(region.clone(), target_window_handle) {
            Ok(snapshot) => return Ok(Some(finalize_snapshot(snapshot, region, started_at))),
            Err(native_error) => {
                crate::logger::warn(format!(
                    "native UI Automation failed; using bounded legacy fallback: {native_error}"
                ));

                // Native UIA is the fast path. Some third-party providers can
                // nevertheless wedge a single COM request. A fresh PowerShell
                // apartment is an independent recovery path and is preferable
                // to dropping the prompt's UI context altogether.
                return match capture_legacy_windows_ui_context(
                    // The minimal fallback below still needs this region if
                    // the legacy collector times out or returns no snapshot.
                    region.clone(),
                    allow_clipboard_selection,
                    target_window_handle,
                ) {
                    Ok(Some(mut snapshot)) => {
                        snapshot.diagnostics.warnings.push(format!(
                            "Native UI Automation was unavailable for this capture; Waey used the bounded legacy collector instead ({native_error})."
                        ));
                        Ok(Some(snapshot))
                    }
                    Ok(None) => Ok(Some(minimal_windows_snapshot(
                        region,
                        target_window_handle,
                        started_at,
                        native_error,
                        "The legacy collector returned no screen snapshot.".to_string(),
                    ))),
                    Err(legacy_error) => {
                        crate::logger::warn(format!(
                            "legacy UI Automation fallback failed; sending minimal screen identity: {legacy_error}"
                        ));
                        Ok(Some(minimal_windows_snapshot(
                            region,
                            target_window_handle,
                            started_at,
                            native_error,
                            legacy_error,
                        )))
                    }
                };
            }
        }
    }
}

pub fn warm_up_windows_ui_automation() {
    #[cfg(target_os = "windows")]
    super::windows_native_uia::warm_up();
}

/// Executes only an already validated semantic action against the window that
/// produced the current UI context. The persistent native worker re-resolves
/// the control before invoking it; no coordinates or shell command are used.
pub fn execute_desktop_action(
    action: DesktopAction,
    target_window_handle: Option<isize>,
) -> Result<DesktopActionResult, String> {
    #[cfg(target_os = "windows")]
    {
        let target_window_handle = target_window_handle
            .filter(|handle| *handle != 0)
            .ok_or_else(|| {
                "Open Waey from the target app before applying a desktop action.".to_string()
            })?;
        return super::windows_native_uia::invoke(action, target_window_handle);
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (action, target_window_handle);
        Err("Verified desktop actions are currently available on Windows only.".to_string())
    }
}

fn capture_legacy_windows_ui_context(
    region: Option<UiContextRect>,
    allow_clipboard_selection: bool,
    target_window_handle: Option<isize>,
) -> Result<Option<ScreenContextSnapshot>, String> {
    let started_at = Instant::now();
    let raw_snapshot = run_collector(allow_clipboard_selection, target_window_handle)?;
    let snapshot =
        serde_json::from_str::<ScreenContextSnapshot>(raw_snapshot.trim_start_matches('\u{feff}'))
            .map_err(|error| format!("UI Automation returned invalid screen data: {error}"))?;

    if snapshot.elements.is_empty()
        && snapshot
            .active_window_title
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
    {
        return Err("UI Automation returned no active window or readable controls.".to_string());
    }

    Ok(Some(finalize_snapshot(snapshot, region, started_at)))
}

fn finalize_snapshot(
    mut snapshot: ScreenContextSnapshot,
    region: Option<UiContextRect>,
    started_at: Instant,
) -> ScreenContextSnapshot {
    let normalized_region = region.clone();
    let collector = snapshot.diagnostics.collector.clone();
    snapshot.schema_version = SCREEN_CONTEXT_SCHEMA_VERSION;
    snapshot.captured_at = timestamp_millis();
    snapshot.region = region;
    let mut normalized = normalize_snapshot(
        snapshot,
        normalized_region.as_ref(),
        started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
    );
    normalized.diagnostics.collector = collector;
    normalized
}

fn minimal_windows_snapshot(
    region: Option<UiContextRect>,
    target_window_handle: Option<isize>,
    started_at: Instant,
    native_error: String,
    legacy_error: String,
) -> ScreenContextSnapshot {
    let window_handle = target_window_handle
        .filter(|handle| *handle != 0)
        .or_else(capture_foreground_window_handle);
    let warning = format!(
        "Waey could not enumerate the full UI tree for this capture. Native collector: {native_error}. Legacy fallback: {legacy_error}."
    );

    finalize_snapshot(
        ScreenContextSnapshot {
            schema_version: SCREEN_CONTEXT_SCHEMA_VERSION,
            platform: "windows".to_string(),
            active_window_title: window_handle
                .and_then(window_title_from_handle)
                .or_else(|| Some("Current Windows desktop (window title unavailable)".to_string())),
            active_app_name: None,
            selected_text: None,
            selected_text_source: None,
            captured_at: timestamp_millis(),
            region: region.clone(),
            cursor: capture_cursor_position(),
            active_window_bounds: None,
            focused_element: None,
            pointed_element: None,
            visible_windows: Vec::new(),
            elements: Vec::new(),
            diagnostics: ScreenContextDiagnostics {
                collector: ScreenContextCollector::NativeUia,
                status: ScreenContextCollectionStatus::Partial,
                elapsed_ms: started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                element_count: 0,
                truncated: true,
                warnings: vec![warning],
                ..Default::default()
            },
        },
        region,
        started_at,
    )
}

fn window_title_from_handle(window_handle: isize) -> Option<String> {
    #[cfg(target_os = "windows")]
    unsafe {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetWindowTextLengthW(hwnd: isize) -> i32;
            fn GetWindowTextW(hwnd: isize, text: *mut u16, maximum_count: i32) -> i32;
        }

        let length = GetWindowTextLengthW(window_handle).max(0) as usize;
        let mut text = vec![0_u16; length.saturating_add(1)];
        let copied =
            GetWindowTextW(window_handle, text.as_mut_ptr(), text.len() as i32).max(0) as usize;

        (copied > 0)
            .then(|| String::from_utf16_lossy(&text[..copied]))
            .filter(|title| !title.trim().is_empty())
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = window_handle;
        None
    }
}

fn run_collector(
    allow_clipboard_selection: bool,
    target_window_handle: Option<isize>,
) -> Result<String, String> {
    let run_id = format!("{}_{}", std::process::id(), timestamp_millis());
    let script_path = collector_script_path();
    let output_path = temporary_file_path(&run_id, "json");

    let directory = script_path
        .parent()
        .ok_or_else(|| "Unable to resolve the UI Automation working directory.".to_string())?;
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    ensure_collector_script(&script_path)?;
    let result = (|| {
        run_powershell_hidden(
            &script_path,
            &output_path,
            allow_clipboard_selection,
            target_window_handle,
            LEGACY_FALLBACK_TIMEOUT,
        )?;

        let json = fs::read_to_string(&output_path)
            .map_err(|error| format!("UI Automation collector did not produce output: {error}"))?;
        if json.trim().is_empty() {
            return Err("UI Automation collector returned an empty screen snapshot.".to_string());
        }

        Ok(json)
    })();

    let _ = fs::remove_file(output_path);

    result
}

fn collector_script_path() -> PathBuf {
    std::env::temp_dir()
        .join("waey")
        .join("screen-intelligence")
        .join(COLLECTOR_VERSION)
        .join("windows-uia-collector.ps1")
}

fn temporary_file_path(run_id: &str, extension: &str) -> PathBuf {
    std::env::temp_dir()
        .join("waey")
        .join("screen-intelligence")
        .join(COLLECTOR_VERSION)
        .join(format!("context-{run_id}.{extension}"))
}

fn ensure_collector_script(path: &PathBuf) -> Result<(), String> {
    let expected = powershell_file_content(UIA_COLLECTOR_SCRIPT);
    let current = fs::read_to_string(path).ok();

    if current.as_deref() != Some(expected.as_str()) {
        fs::write(path, expected).map_err(|error| error.to_string())?;
    }

    Ok(())
}

fn powershell_file_content(script: &str) -> String {
    format!(
        "param([string]$OutputFile, [switch]$AllowClipboardSelection, [Int64]$TargetHwnd = 0)\n{script}"
    )
}

fn powershell_arguments(
    script_path: &PathBuf,
    output_path: &PathBuf,
    allow_clipboard_selection: bool,
    target_window_handle: Option<isize>,
) -> Vec<String> {
    let mut arguments = vec![
        "-NoLogo".to_string(),
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-File".to_string(),
        script_path.to_string_lossy().to_string(),
        "-OutputFile".to_string(),
        output_path.to_string_lossy().to_string(),
    ];

    if allow_clipboard_selection {
        arguments.push("-AllowClipboardSelection".to_string());
    }

    arguments.push("-TargetHwnd".to_string());
    arguments.push(target_window_handle.unwrap_or_default().to_string());
    arguments
}

fn run_powershell_hidden(
    script_path: &PathBuf,
    output_path: &PathBuf,
    allow_clipboard_selection: bool,
    target_window_handle: Option<isize>,
    timeout: Duration,
) -> Result<(), String> {
    // A direct child lets the timeout terminate the collector itself.
    let powershell_path = std::env::var("SystemRoot")
        .map(|root| format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"))
        .unwrap_or_else(|_| "powershell.exe".to_string());
    let mut command = Command::new(powershell_path);
    command
        .args(powershell_arguments(
            script_path,
            output_path,
            allow_clipboard_selection,
            target_window_handle,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let started_at = Instant::now();

    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return if status.success() {
                Ok(())
            } else {
                Err(format!(
                    "UI Automation collector exited with status {status}."
                ))
            };
        }

        if started_at.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "UI Automation timed out after {} ms.",
                timeout.as_millis()
            ));
        }

        thread::sleep(Duration::from_millis(15));
    }
}

fn timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

const UIA_COLLECTOR_SCRIPT: &str = r#"
Add-Type @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class WaeyNativeWindow {
  [DllImport("user32.dll", SetLastError = true)]
  public static extern IntPtr GetForegroundWindow();

  [DllImport("user32.dll", SetLastError = true)]
  public static extern bool SetProcessDPIAware();

  [DllImport("user32.dll", SetLastError = true)]
  public static extern bool SetProcessDpiAwarenessContext(IntPtr value);

  [DllImport("shcore.dll")]
  public static extern int SetProcessDpiAwareness(int value);

  [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW", CharSet = CharSet.Unicode)]
  public static extern IntPtr SendMessageTimeout(
    IntPtr hWnd,
    uint message,
    IntPtr wParam,
    IntPtr lParam,
    uint flags,
    uint timeout,
    out IntPtr result
  );

  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  public static extern int GetClassName(IntPtr hWnd, StringBuilder className, int maxCount);

  public static void EnablePerMonitorDpiAwareness() {
    try { if (SetProcessDpiAwarenessContext(new IntPtr(-4))) { return; } } catch {}
    try { if (SetProcessDpiAwareness(2) == 0) { return; } } catch {}
    try { SetProcessDPIAware(); } catch {}
  }

  public static bool IsChromiumWindow(IntPtr handle) {
    try {
      var buffer = new StringBuilder(256);
      GetClassName(handle, buffer, buffer.Capacity);
      return buffer.ToString().StartsWith("Chrome_WidgetWin", StringComparison.OrdinalIgnoreCase);
    } catch { return false; }
  }
}
"@

[WaeyNativeWindow]::EnablePerMonitorDpiAwareness()
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Windows.Forms

$MaxDepth = 10
$MaxElements = 420
$CollectionBudgetMs = 700
$TerminalRoles = @('DataItem', 'Cell', 'TreeItem')
$ScaffoldRoles = @('Pane', 'Group', 'Custom')

function Clean-Text([string]$value, [int]$maxLength = 240) {
  if ([string]::IsNullOrWhiteSpace($value)) { return $null }
  $clean = ($value -replace '\s+', ' ').Trim()
  if ($clean.Length -gt $maxLength) { return $clean.Substring(0, $maxLength - 1) + '…' }
  return $clean
}

function Get-ControlTypeName($element) {
  try {
    $programmatic = $element.Current.ControlType.ProgrammaticName
    if ($programmatic.StartsWith('ControlType.')) { return $programmatic.Substring(12) }
    return $programmatic
  } catch { return 'Unknown' }
}

function Get-ElementText($element, [string]$role) {
  try {
    if ($element.GetCurrentPropertyValue([System.Windows.Automation.AutomationElement]::IsPasswordProperty)) { return $null }
  } catch {}

  if ($role -notin @('Edit', 'Document', 'Text')) { return $null }
  try {
    $valuePattern = $element.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
    $value = Clean-Text $valuePattern.Current.Value 8000
    if ($value) { return $value }
  } catch {}
  try {
    $textPattern = $element.GetCurrentPattern([System.Windows.Automation.TextPattern]::Pattern)
    return Clean-Text ($textPattern.DocumentRange.GetText(8000)) 8000
  } catch { return $null }
}

function Get-SelectedText($element) {
  try {
    if ($element.GetCurrentPropertyValue([System.Windows.Automation.AutomationElement]::IsPasswordProperty)) { return $null }
    $textPattern = $element.GetCurrentPattern([System.Windows.Automation.TextPattern]::Pattern)
    $selection = $textPattern.GetSelection()
    if ($null -eq $selection -or $selection.Count -eq 0) { return $null }
    return Clean-Text ($selection[0].GetText(2400)) 2400
  } catch { return $null }
}

function Get-ClipboardSelectedText {
  $originalClipboard = $null
  try { $originalClipboard = [System.Windows.Forms.Clipboard]::GetDataObject() } catch {}
  try {
    [System.Windows.Forms.SendKeys]::SendWait('^c')
    Start-Sleep -Milliseconds 80
    if ([System.Windows.Forms.Clipboard]::ContainsText()) {
      return Clean-Text ([System.Windows.Forms.Clipboard]::GetText()) 2400
    }
    return $null
  } catch { return $null }
  finally {
    if ($null -ne $originalClipboard) {
      try { [System.Windows.Forms.Clipboard]::SetDataObject($originalClipboard, $true) } catch {}
    }
  }
}

function Get-ParentTrail($element) {
  $walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
  $trail = New-Object System.Collections.Generic.List[string]
  $current = $element
  for ($index = 0; $index -lt 6; $index++) {
    try {
      $current = $walker.GetParent($current)
      if ($null -eq $current) { break }
      $role = Get-ControlTypeName $current
      $name = Clean-Text $current.Current.Name 80
      if ($role -eq 'Desktop') { break }
      if ($name) { $trail.Add("$role `"$name`"") } else { $trail.Add($role) }
    } catch { break }
  }
  return $trail.ToArray()
}

function Convert-Element($element, [int]$cursorX, [int]$cursorY, [int]$depth) {
  try {
    $isPassword = [bool]$element.GetCurrentPropertyValue([System.Windows.Automation.AutomationElement]::IsPasswordProperty)
    if ($isPassword) { return $null }
    $rect = $element.Current.BoundingRectangle
    if ($rect.Width -le 0 -or $rect.Height -le 0) { return $null }

    $role = Get-ControlTypeName $element
    $name = Clean-Text $element.Current.Name 240
    $automationId = Clean-Text $element.Current.AutomationId 160
    $className = Clean-Text $element.Current.ClassName 160
    $isOffscreen = [bool]$element.Current.IsOffscreen
    $isEnabled = [bool]$element.Current.IsEnabled
    $focused = [bool]$element.Current.HasKeyboardFocus
    $underCursor = $cursorX -ge $rect.Left -and $cursorX -le $rect.Right -and $cursorY -ge $rect.Top -and $cursorY -le $rect.Bottom
    $includeLongText = $focused -or $underCursor
    $value = if ($includeLongText) { Get-ElementText $element $role } else { $null }
    $selectedText = if ($role -in @('Edit', 'Document')) { Get-SelectedText $element } else { $null }

    if ([string]::IsNullOrWhiteSpace($name) -and [string]::IsNullOrWhiteSpace($value) -and [string]::IsNullOrWhiteSpace($selectedText) -and -not $focused -and -not $underCursor) { return $null }

    return [PSCustomObject]@{
      role = $role
      name = if ($name) { $name } else { '' }
      value = $value
      selectedText = $selectedText
      automationId = $automationId
      className = $className
      bounds = [PSCustomObject]@{
        x = [int][Math]::Round($rect.Left)
        y = [int][Math]::Round($rect.Top)
        width = [uint32][Math]::Round($rect.Width)
        height = [uint32][Math]::Round($rect.Height)
      }
      focused = $focused
      underCursor = $underCursor
      isEnabled = $isEnabled
      isOffscreen = $isOffscreen
      depth = [uint16]$depth
      childCount = [uint16]0
      parentTrail = if ($focused -or $underCursor -or $selectedText) { @(Get-ParentTrail $element) } else { @() }
    }
  } catch { return $null }
}

function Is-EmptyScaffold($item) {
  return $ScaffoldRoles -contains $item.role -and [string]::IsNullOrWhiteSpace($item.name) -and [string]::IsNullOrWhiteSpace($item.value) -and -not $item.focused -and -not $item.underCursor
}

function Walk-Elements($root, [int]$cursorX, [int]$cursorY) {
  $walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
  $queue = New-Object System.Collections.Queue
  $queue.Enqueue([PSCustomObject]@{ Element = $root; Depth = 0 })
  $items = New-Object System.Collections.Generic.List[object]
  $timer = [System.Diagnostics.Stopwatch]::StartNew()

  while ($queue.Count -gt 0 -and $items.Count -lt $MaxElements -and $timer.ElapsedMilliseconds -lt $CollectionBudgetMs) {
    $current = $queue.Dequeue()
    $item = Convert-Element $current.Element $cursorX $cursorY $current.Depth
    if ($null -ne $item -and -not (Is-EmptyScaffold $item)) { $items.Add($item) }

    if ($current.Depth -ge $MaxDepth -or ($null -ne $item -and $TerminalRoles -contains $item.role)) { continue }
    try {
      $child = $walker.GetFirstChild($current.Element)
      while ($null -ne $child) {
        $queue.Enqueue([PSCustomObject]@{ Element = $child; Depth = $current.Depth + 1 })
        $child = $walker.GetNextSibling($child)
      }
    } catch {}
  }
  return $items.ToArray()
}

function Get-VisibleWindows {
  $items = New-Object System.Collections.Generic.List[object]
  try {
    $walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
    $window = $walker.GetFirstChild([System.Windows.Automation.AutomationElement]::RootElement)
    while ($null -ne $window -and $items.Count -lt 8) {
      try {
        $rect = $window.Current.BoundingRectangle
        $title = Clean-Text $window.Current.Name 240
        if ($window.Current.IsOffscreen -or $rect.Width -le 0 -or $rect.Height -le 0 -or -not $title) { continue }
        $processName = $null
        try { $processName = (Get-Process -Id $window.Current.ProcessId -ErrorAction SilentlyContinue).ProcessName } catch {}
        $items.Add([PSCustomObject]@{
          title = $title
          appName = $processName
          bounds = [PSCustomObject]@{ x = [int]$rect.Left; y = [int]$rect.Top; width = [uint32]$rect.Width; height = [uint32]$rect.Height }
        })
      } catch {}
      $window = $walker.GetNextSibling($window)
    }
  } catch {}
  return $items.ToArray()
}

function Wake-ChromiumAccessibility([IntPtr]$windowHandle) {
  if ($windowHandle -eq [IntPtr]::Zero) { return }
  try {
    $result = [IntPtr]::Zero
    [WaeyNativeWindow]::SendMessageTimeout(
      $windowHandle,
      0x003D,
      [IntPtr]::Zero,
      [IntPtr](-25),
      0x0002,
      250,
      [ref]$result
    ) | Out-Null
  } catch {}
}

function Get-ShallowElementCount($root) {
  if ($null -eq $root) { return 0 }
  $count = 0
  try {
    $walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
    $child = $walker.GetFirstChild($root)
    while ($null -ne $child -and $count -lt 24) {
      $count++
      $grandchild = $walker.GetFirstChild($child)
      while ($null -ne $grandchild -and $count -lt 24) {
        $count++
        $grandchild = $walker.GetNextSibling($grandchild)
      }
      $child = $walker.GetNextSibling($child)
    }
  } catch {}
  return $count
}

$cursor = [System.Windows.Forms.Cursor]::Position
$activeWindow = $null
$targetHandle = [IntPtr]::Zero
try {
  # The target is captured before Waey hides. A spawned PowerShell process can
  # briefly become foreground, so GetForegroundWindow here is only a fallback.
  if ($TargetHwnd -ne 0) { $targetHandle = [IntPtr]$TargetHwnd }
  if ($targetHandle -eq [IntPtr]::Zero) { $targetHandle = [WaeyNativeWindow]::GetForegroundWindow() }
  if ($targetHandle -ne [IntPtr]::Zero) { $activeWindow = [System.Windows.Automation.AutomationElement]::FromHandle($targetHandle) }
} catch {}

if ($targetHandle -ne [IntPtr]::Zero -and [WaeyNativeWindow]::IsChromiumWindow($targetHandle)) {
  $focusHandler = $null
  try {
    $focusHandler = [System.Windows.Automation.AutomationFocusChangedEventHandler]{ param($sender, $eventArgs) }
    [System.Windows.Automation.Automation]::AddAutomationFocusChangedEventHandler($focusHandler)
  } catch {}

  Wake-ChromiumAccessibility $targetHandle
  for ($attempt = 0; $attempt -lt 4; $attempt++) {
    if ((Get-ShallowElementCount $activeWindow) -gt 10) { break }
    Start-Sleep -Milliseconds 100
    try { $activeWindow = [System.Windows.Automation.AutomationElement]::FromHandle($targetHandle) } catch {}
  }
}

if ($null -eq $activeWindow) {
  try { $activeWindow = [System.Windows.Automation.AutomationElement]::FocusedElement } catch {}
}

$focusedElement = $null
$pointedElement = $null
try { $focusedElement = [System.Windows.Automation.AutomationElement]::FocusedElement } catch {}
try { $pointedElement = [System.Windows.Automation.AutomationElement]::FromPoint($cursor) } catch {}

if ($null -ne $activeWindow) {
  try {
    $targetProcessId = $activeWindow.Current.ProcessId
    if ($null -ne $focusedElement -and $focusedElement.Current.ProcessId -ne $targetProcessId) {
      $focusedElement = $null
    }
    if ($null -ne $pointedElement -and $pointedElement.Current.ProcessId -ne $targetProcessId) {
      $pointedElement = $null
    }
  } catch {}
}

$activeWindowTitle = $null
$activeAppName = $null
$activeWindowBounds = $null
if ($null -ne $activeWindow) {
  try { $activeWindowTitle = Clean-Text $activeWindow.Current.Name 240 } catch {}
  try { $activeAppName = (Get-Process -Id $activeWindow.Current.ProcessId -ErrorAction SilentlyContinue).ProcessName } catch {}
  try {
    $rect = $activeWindow.Current.BoundingRectangle
    $activeWindowBounds = [PSCustomObject]@{ x = [int]$rect.Left; y = [int]$rect.Top; width = [uint32]$rect.Width; height = [uint32]$rect.Height }
  } catch {}
}

$focused = if ($null -ne $focusedElement) { Convert-Element $focusedElement $cursor.X $cursor.Y 0 } else { $null }
$pointed = if ($null -ne $pointedElement) { Convert-Element $pointedElement $cursor.X $cursor.Y 0 } else { $null }
$selectedText = if ($null -ne $focused) { $focused.selectedText } else { $null }
$selectedTextSource = if ($selectedText) { 'uia' } else { $null }
if (-not $selectedText -and $AllowClipboardSelection) {
  $selectedText = Get-ClipboardSelectedText
  if ($selectedText) { $selectedTextSource = 'clipboard' }
}

$snapshot = [PSCustomObject]@{
  platform = 'windows'
  activeWindowTitle = $activeWindowTitle
  activeAppName = $activeAppName
  selectedText = $selectedText
  selectedTextSource = $selectedTextSource
  capturedAt = 0
  region = $null
  cursor = [PSCustomObject]@{ x = [int]$cursor.X; y = [int]$cursor.Y }
  activeWindowBounds = $activeWindowBounds
  focusedElement = $focused
  pointedElement = $pointed
  visibleWindows = @(Get-VisibleWindows)
  elements = if ($null -ne $activeWindow) { @(Walk-Elements $activeWindow $cursor.X $cursor.Y) } else { @() }
}

$json = $snapshot | ConvertTo-Json -Depth 10 -Compress
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($OutputFile, $json, $utf8NoBom)
"#;

#[cfg(test)]
mod tests {
    use super::{powershell_arguments, powershell_file_content};
    use std::path::PathBuf;

    #[test]
    fn collector_uses_a_switch_for_optional_clipboard_selection() {
        let script_path = PathBuf::from("C:\\temp\\collector.ps1");
        let output_path = PathBuf::from("C:\\temp\\context.json");

        let without_clipboard = powershell_arguments(&script_path, &output_path, false, Some(42));
        let with_clipboard = powershell_arguments(&script_path, &output_path, true, Some(42));

        assert!(!without_clipboard
            .iter()
            .any(|argument| argument == "-AllowClipboardSelection"));
        assert!(with_clipboard
            .iter()
            .any(|argument| argument == "-AllowClipboardSelection"));
        assert!(powershell_file_content("").contains("[switch]$AllowClipboardSelection"));
    }
}
