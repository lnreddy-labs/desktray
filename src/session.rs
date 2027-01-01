//! Session-scoped persistent element reference (`@e` / `@w`) registry,
//! TTL + event-driven snapshot caching, visual state deduplication, and
//! smart reference staleness detection.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::models::{AxNode, AxSnapshot, ElementSelector, RefScope, WindowInfo};

/// Default session ID used when single-action callers omit `session_id`.
pub const DEFAULT_SESSION_ID: &str = "default";

/// UI change event emitted by Windows UIA3 event listeners or local actuation.
#[derive(Debug, Clone)]
pub enum UiChangeEvent {
    StructureChanged { window_id: Option<String> },
    PropertyChanged { window_id: Option<String>, runtime_id: Option<String> },
    FocusChanged { window_id: Option<String> },
    WindowOpened { window_id: String },
    WindowClosed { window_id: String },
    BrowserTabChanged { tab_id: Option<String> },
    ActionMutated { scope: RefScope, target_id: Option<String> },
}

/// Hint used to reacquire a stale `@e` element without dumping the entire desktop tree.
#[derive(Debug, Clone)]
pub struct ElementLocatorHint {
    pub ref_id: String,
    pub window_id: Option<String>,
    pub pid: Option<u32>,
    pub process_name: Option<String>,
    pub runtime_id: Option<String>,
    pub automation_id: Option<String>,
    pub role: String,
    pub name: String,
    pub class_name: Option<String>,
}

/// Persistent cached reference entry bound to window & process identity.
#[derive(Debug, Clone)]
pub struct CachedElementRef {
    pub node: AxNode,
    pub window_id: String,
    pub pid: Option<u32>,
    pub process_name: Option<String>,
    pub window_title: String,
    pub captured_at: Instant,
    pub generation: u64,
    pub stale: bool,
}

impl CachedElementRef {
    pub fn is_expired(&self, ttl: Duration) -> bool {
        self.stale || self.captured_at.elapsed() > ttl
    }

    pub fn to_locator_hint(&self) -> ElementLocatorHint {
        ElementLocatorHint {
            ref_id: self.node.ref_id.clone(),
            window_id: Some(self.window_id.clone()),
            pid: self.pid.or(self.node.pid),
            process_name: self.process_name.clone(),
            runtime_id: self.node.backend_id.clone(),
            automation_id: self.node.automation_id.clone(),
            role: self.node.role.clone(),
            name: self.node.name.clone(),
            class_name: self.node.class_name.clone(),
        }
    }
}

/// Cached accessibility snapshot with timestamp and generation tag.
#[derive(Debug, Clone)]
pub struct CachedSnapshot {
    pub snapshot: AxSnapshot,
    pub captured_at: Instant,
    pub generation: u64,
    pub invalidated: bool,
}

impl CachedSnapshot {
    pub fn is_fresh(&self, ttl: Duration) -> bool {
        !self.invalidated && self.captured_at.elapsed() <= ttl
    }
}

/// Cached visual verification state for avoiding redundant screenshots on unchanged screens.
#[derive(Debug, Clone)]
pub struct CachedVisualState {
    pub target_id: String,
    pub tree_hash: String,
    pub frame_id: Option<String>,
    pub dhash: Option<String>,
    pub captured_at: Instant,
    pub dirty: bool,
}

/// Result of resolving an `@eN` or `@wN` reference from a session.
#[derive(Debug, Clone)]
pub enum RefLookup {
    /// Fresh reference bound to a valid window/process.
    Fresh(CachedElementRef),
    /// Reference exists but is stale (TTL expired, UI event fired, or mutation occurred) and should be reacquired.
    Stale(CachedElementRef),
    /// Reference was never registered in this session.
    Missing,
}

/// Telemetry counters for cache efficiency diagnostics.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CacheMetrics {
    pub snapshot_hits: u64,
    pub snapshot_misses: u64,
    pub ref_hits: u64,
    pub ref_stale_reacquisitions: u64,
    pub ref_misses: u64,
    pub invalidation_events: u64,
    pub visual_captures_avoided: u64,
}

/// Isolated state for a single automation session.
#[derive(Debug, Default)]
pub struct AutomationSession {
    pub session_id: String,
    pub generation: u64,
    /// Active desktop refs (`@e1..@eN`) for the most recently inspected desktop window.
    pub desktop_refs: HashMap<String, CachedElementRef>,
    /// Per-window desktop refs so inspecting Window B doesn't destroy Window A's refs.
    pub desktop_refs_by_window: HashMap<String, HashMap<String, CachedElementRef>>,
    pub active_desktop_window_id: Option<String>,
    pub active_desktop_pid: Option<u32>,
    pub active_desktop_process: Option<String>,
    /// Active browser refs (`@w1..@wN`) for the most recently inspected browser tab.
    pub browser_refs: HashMap<String, CachedElementRef>,
    pub browser_refs_by_tab: HashMap<String, HashMap<String, CachedElementRef>>,
    pub active_browser_tab_id: Option<String>,
    /// Cached full snapshots keyed by `(scope, target_id)`.
    pub snapshots: HashMap<(RefScope, String), CachedSnapshot>,
    /// Cached visual state keyed by target_id.
    pub visual_cache: HashMap<String, CachedVisualState>,
}

impl AutomationSession {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            ..Default::default()
        }
    }

    pub fn record_snapshot(&mut self, snap: &AxSnapshot, win_info: Option<&WindowInfo>) {
        self.generation += 1;
        let now = Instant::now();
        let pid = snap.pid.or_else(|| win_info.map(|w| w.pid));
        let process_name = snap
            .process_name
            .clone()
            .or_else(|| win_info.map(|w| w.process_name.clone()));

        let mut map = HashMap::with_capacity(snap.nodes.len());
        for node in &snap.nodes {
            let mut enriched = node.clone();
            if enriched.window_id.is_none() {
                enriched.window_id = Some(snap.target_id.clone());
            }
            if enriched.pid.is_none() {
                enriched.pid = pid;
            }
            map.insert(
                node.ref_id.clone(),
                CachedElementRef {
                    node: enriched,
                    window_id: snap.target_id.clone(),
                    pid,
                    process_name: process_name.clone(),
                    window_title: snap.title.clone(),
                    captured_at: now,
                    generation: self.generation,
                    stale: false,
                },
            );
        }

        match snap.scope {
            RefScope::Desktop => {
                self.desktop_refs = map.clone();
                self.desktop_refs_by_window
                    .insert(snap.target_id.clone(), map);
                self.active_desktop_window_id = Some(snap.target_id.clone());
                self.active_desktop_pid = pid;
                self.active_desktop_process = process_name;
            }
            RefScope::Browser => {
                self.browser_refs = map.clone();
                self.browser_refs_by_tab.insert(snap.target_id.clone(), map);
                self.active_browser_tab_id = Some(snap.target_id.clone());
            }
        }

        self.snapshots.insert(
            (snap.scope, snap.target_id.clone()),
            CachedSnapshot {
                snapshot: snap.clone(),
                captured_at: now,
                generation: self.generation,
                invalidated: false,
            },
        );
    }

    pub fn lookup_ref(
        &self,
        ref_id: &str,
        window_or_tab_id: Option<&str>,
        ttl: Duration,
    ) -> RefLookup {
        let entry = if ref_id.starts_with("@w") {
            match window_or_tab_id {
                Some(tid) => self
                    .browser_refs_by_tab
                    .get(tid)
                    .and_then(|m| m.get(ref_id)),
                None => self.browser_refs.get(ref_id),
            }
        } else {
            match window_or_tab_id {
                Some(wid) => self
                    .desktop_refs_by_window
                    .get(wid)
                    .and_then(|m| m.get(ref_id)),
                None => self.desktop_refs.get(ref_id),
            }
        };

        match entry {
            Some(c) if !c.is_expired(ttl) => RefLookup::Fresh(c.clone()),
            Some(c) => RefLookup::Stale(c.clone()),
            None => RefLookup::Missing,
        }
    }

    /// Find matching nodes in cached refs for a target window/tab using a semantic selector.
    pub fn query_cached(
        &self,
        scope: RefScope,
        target_id: Option<&str>,
        selector: &ElementSelector,
        ttl: Duration,
    ) -> Option<Vec<AxNode>> {
        let key_target = match scope {
            RefScope::Desktop => target_id
                .map(str::to_string)
                .or_else(|| self.active_desktop_window_id.clone()),
            RefScope::Browser => target_id
                .map(str::to_string)
                .or_else(|| self.active_browser_tab_id.clone()),
        }?;
        let cached = self.snapshots.get(&(scope, key_target))?;
        if !cached.is_fresh(ttl) {
            return None;
        }
        let matches: Vec<AxNode> = cached
            .snapshot
            .nodes
            .iter()
            .filter(|n| selector.matches(n))
            .cloned()
            .collect();
        Some(matches)
    }

    pub fn update_reacquired_ref(&mut self, original_ref_id: &str, fresh_node: AxNode) {
        let now = Instant::now();
        let target_id = fresh_node
            .window_id
            .clone()
            .or_else(|| self.active_desktop_window_id.clone())
            .unwrap_or_default();
        let updated = CachedElementRef {
            node: AxNode {
                ref_id: original_ref_id.to_string(),
                ..fresh_node
            },
            window_id: target_id.clone(),
            pid: self.active_desktop_pid,
            process_name: self.active_desktop_process.clone(),
            window_title: String::new(),
            captured_at: now,
            generation: self.generation,
            stale: false,
        };
        if original_ref_id.starts_with("@w") {
            self.browser_refs
                .insert(original_ref_id.to_string(), updated.clone());
            if let Some(m) = self.browser_refs_by_tab.get_mut(&target_id) {
                m.insert(original_ref_id.to_string(), updated);
            }
        } else {
            self.desktop_refs
                .insert(original_ref_id.to_string(), updated.clone());
            if let Some(m) = self.desktop_refs_by_window.get_mut(&target_id) {
                m.insert(original_ref_id.to_string(), updated);
            }
        }
    }

    pub fn mark_window_stale(&mut self, window_id: Option<&str>) {
        match window_id {
            Some(wid) => {
                if let Some(s) = self.snapshots.get_mut(&(RefScope::Desktop, wid.to_string())) {
                    s.invalidated = true;
                }
                if let Some(refs) = self.desktop_refs_by_window.get_mut(wid) {
                    for r in refs.values_mut() {
                        r.stale = true;
                    }
                }
                if self.active_desktop_window_id.as_deref() == Some(wid) {
                    for r in self.desktop_refs.values_mut() {
                        r.stale = true;
                    }
                }
                if let Some(v) = self.visual_cache.get_mut(wid) {
                    v.dirty = true;
                }
            }
            None => {
                for ((scope, _), s) in &mut self.snapshots {
                    if *scope == RefScope::Desktop {
                        s.invalidated = true;
                    }
                }
                for r in self.desktop_refs.values_mut() {
                    r.stale = true;
                }
                for map in self.desktop_refs_by_window.values_mut() {
                    for r in map.values_mut() {
                        r.stale = true;
                    }
                }
                for v in self.visual_cache.values_mut() {
                    v.dirty = true;
                }
            }
        }
    }

    pub fn remove_window(&mut self, window_id: &str) {
        self.snapshots
            .remove(&(RefScope::Desktop, window_id.to_string()));
        self.desktop_refs_by_window.remove(window_id);
        self.visual_cache.remove(window_id);
        if self.active_desktop_window_id.as_deref() == Some(window_id) {
            self.desktop_refs.clear();
            self.active_desktop_window_id = None;
            self.active_desktop_pid = None;
            self.active_desktop_process = None;
        }
    }

    pub fn mark_browser_stale(&mut self, tab_id: Option<&str>) {
        match tab_id {
            Some(tid) => {
                if let Some(s) = self.snapshots.get_mut(&(RefScope::Browser, tid.to_string())) {
                    s.invalidated = true;
                }
                if let Some(refs) = self.browser_refs_by_tab.get_mut(tid) {
                    for r in refs.values_mut() {
                        r.stale = true;
                    }
                }
                if self.active_browser_tab_id.as_deref() == Some(tid) {
                    for r in self.browser_refs.values_mut() {
                        r.stale = true;
                    }
                }
            }
            None => {
                for ((scope, _), s) in &mut self.snapshots {
                    if *scope == RefScope::Browser {
                        s.invalidated = true;
                    }
                }
                for r in self.browser_refs.values_mut() {
                    r.stale = true;
                }
                for map in self.browser_refs_by_tab.values_mut() {
                    for r in map.values_mut() {
                        r.stale = true;
                    }
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.desktop_refs.clear();
        self.desktop_refs_by_window.clear();
        self.browser_refs.clear();
        self.browser_refs_by_tab.clear();
        self.snapshots.clear();
        self.visual_cache.clear();
        self.active_desktop_window_id = None;
        self.active_desktop_pid = None;
        self.active_desktop_process = None;
        self.active_browser_tab_id = None;
    }
}

/// Manages all automation sessions, snapshot caches, and event-driven invalidation.
pub struct SessionManager {
    sessions: HashMap<String, AutomationSession>,
    ref_ttl: Duration,
    snapshot_ttl: Duration,
    metrics: CacheMetrics,
}

impl SessionManager {
    pub fn new(ref_ttl_secs: u64, snapshot_cache_ttl_ms: u64) -> Self {
        let mut sessions = HashMap::new();
        sessions.insert(
            DEFAULT_SESSION_ID.to_string(),
            AutomationSession::new(DEFAULT_SESSION_ID),
        );
        Self {
            sessions,
            ref_ttl: Duration::from_secs(ref_ttl_secs.max(5)),
            snapshot_ttl: Duration::from_millis(snapshot_cache_ttl_ms),
            metrics: CacheMetrics::default(),
        }
    }

    pub fn ref_ttl(&self) -> Duration {
        self.ref_ttl
    }

    pub fn snapshot_ttl(&self) -> Duration {
        self.snapshot_ttl
    }

    pub fn metrics(&self) -> CacheMetrics {
        self.metrics.clone()
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn get_or_create(&mut self, session_id: Option<&str>) -> &mut AutomationSession {
        let key = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SESSION_ID)
            .to_string();
        self.sessions
            .entry(key.clone())
            .or_insert_with(|| AutomationSession::new(key))
    }

    pub fn get(&self, session_id: Option<&str>) -> Option<&AutomationSession> {
        let key = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SESSION_ID);
        self.sessions.get(key)
    }

    pub fn record_snapshot(
        &mut self,
        session_id: Option<&str>,
        snap: &AxSnapshot,
        win_info: Option<&WindowInfo>,
    ) {
        self.metrics.snapshot_misses += 1;
        let sess = self.get_or_create(session_id);
        sess.record_snapshot(snap, win_info);
        // Also mirror into default session when a named session snapshots, only if default is empty,
        // keeping explicit session isolation intact.
    }

    pub fn get_fresh_snapshot(
        &mut self,
        session_id: Option<&str>,
        scope: RefScope,
        target_id: Option<&str>,
    ) -> Option<AxSnapshot> {
        if self.snapshot_ttl.is_zero() {
            return None;
        }
        let key = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SESSION_ID);
        let sess = self.sessions.get(key)?;
        let resolved_target = match scope {
            RefScope::Desktop => target_id
                .map(str::to_string)
                .or_else(|| sess.active_desktop_window_id.clone()),
            RefScope::Browser => target_id
                .map(str::to_string)
                .or_else(|| sess.active_browser_tab_id.clone()),
        }?;
        let cached = sess.snapshots.get(&(scope, resolved_target))?;
        if cached.is_fresh(self.snapshot_ttl) {
            self.metrics.snapshot_hits += 1;
            let mut snap = cached.snapshot.clone();
            snap.from_cache = true;
            snap.uia_calls = 0;
            snap.duration_ms = 0;
            Some(snap)
        } else {
            None
        }
    }

    pub fn lookup_ref(
        &mut self,
        session_id: Option<&str>,
        ref_id: &str,
        window_or_tab_id: Option<&str>,
    ) -> RefLookup {
        let ttl = self.ref_ttl;
        let res = self
            .get(session_id)
            .map(|s| s.lookup_ref(ref_id, window_or_tab_id, ttl))
            .unwrap_or(RefLookup::Missing);
        match res {
            RefLookup::Fresh(_) => self.metrics.ref_hits += 1,
            RefLookup::Stale(_) => self.metrics.ref_stale_reacquisitions += 1,
            RefLookup::Missing => self.metrics.ref_misses += 1,
        }
        res
    }

    pub fn record_visual_state(
        &mut self,
        session_id: Option<&str>,
        target_id: &str,
        tree_hash: &str,
        frame_id: Option<String>,
        dhash: Option<String>,
    ) {
        let sess = self.get_or_create(session_id);
        sess.visual_cache.insert(
            target_id.to_string(),
            CachedVisualState {
                target_id: target_id.to_string(),
                tree_hash: tree_hash.to_string(),
                frame_id,
                dhash,
                captured_at: Instant::now(),
                dirty: false,
            },
        );
    }

    /// Reuse cached visual state only if not dirty and the accessibility tree hash is unchanged.
    pub fn try_reuse_visual_state(
        &mut self,
        session_id: Option<&str>,
        target_id: &str,
        current_tree_hash: &str,
    ) -> Option<CachedVisualState> {
        let ttl = self.ref_ttl;
        let reusable = self.get(session_id).and_then(|s| {
            let v = s.visual_cache.get(target_id)?;
            if !v.dirty && v.tree_hash == current_tree_hash && v.captured_at.elapsed() <= ttl {
                Some(v.clone())
            } else {
                None
            }
        });
        if reusable.is_some() {
            self.metrics.visual_captures_avoided += 1;
        }
        reusable
    }

    /// Process a UIA3 / browser / action change event to invalidate affected cache entries.
    pub fn handle_ui_event(&mut self, event: UiChangeEvent) {
        self.metrics.invalidation_events += 1;
        match event {
            UiChangeEvent::StructureChanged { window_id }
            | UiChangeEvent::PropertyChanged { window_id, .. }
            | UiChangeEvent::FocusChanged { window_id } => {
                for sess in self.sessions.values_mut() {
                    sess.mark_window_stale(window_id.as_deref());
                }
            }
            UiChangeEvent::WindowOpened { window_id } => {
                for sess in self.sessions.values_mut() {
                    sess.mark_window_stale(Some(&window_id));
                }
            }
            UiChangeEvent::WindowClosed { window_id } => {
                for sess in self.sessions.values_mut() {
                    sess.remove_window(&window_id);
                }
            }
            UiChangeEvent::BrowserTabChanged { tab_id } => {
                for sess in self.sessions.values_mut() {
                    sess.mark_browser_stale(tab_id.as_deref());
                }
            }
            UiChangeEvent::ActionMutated { scope, target_id } => {
                for sess in self.sessions.values_mut() {
                    match scope {
                        RefScope::Desktop => sess.mark_window_stale(target_id.as_deref()),
                        RefScope::Browser => sess.mark_browser_stale(target_id.as_deref()),
                    }
                }
            }
        }
    }

    pub fn invalidate_session(&mut self, session_id: Option<&str>, window_id: Option<&str>) {
        self.metrics.invalidation_events += 1;
        match (session_id, window_id) {
            (Some(sid), Some(wid)) => {
                if let Some(sess) = self.sessions.get_mut(sid) {
                    sess.mark_window_stale(Some(wid));
                }
            }
            (Some(sid), None) => {
                if let Some(sess) = self.sessions.get_mut(sid) {
                    sess.clear();
                }
            }
            (None, Some(wid)) => {
                for sess in self.sessions.values_mut() {
                    sess.mark_window_stale(Some(wid));
                }
            }
            (None, None) => {
                for sess in self.sessions.values_mut() {
                    sess.clear();
                }
            }
        }
    }

    pub fn total_desktop_refs(&self) -> usize {
        self.sessions
            .values()
            .map(|s| s.desktop_refs.len())
            .sum()
    }

    pub fn total_browser_refs(&self) -> usize {
        self.sessions
            .values()
            .map(|s| s.browser_refs.len())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_snap(target: &str, hash: &str) -> AxSnapshot {
        AxSnapshot {
            snapshot_id: "s1".into(),
            scope: RefScope::Desktop,
            target_id: target.into(),
            title: "Notepad".into(),
            captured_at: Utc::now(),
            tree_hash: hash.into(),
            truncated: false,
            nodes: vec![AxNode {
                ref_id: "@e1".into(),
                scope: RefScope::Desktop,
                role: "Document".into(),
                name: "Text Editor".into(),
                value: Some("Hello".into()),
                automation_id: Some("RichEditD2DPT".into()),
                enabled: true,
                focused: true,
                interactive: true,
                depth: 1,
                bounds: None,
                backend_id: Some("42-101".into()),
                class_name: Some("RichEditD2DPT".into()),
                is_offscreen: Some(false),
                pid: Some(9001),
                window_id: Some(target.into()),
                supported_patterns: vec!["Text".into(), "Value".into()],
                is_toggled: None,
                is_expanded: None,
                is_selected: None,
            }],
            pid: Some(9001),
            process_name: Some("notepad.exe".into()),
            scope_mode: crate::models::SnapshotMode::Full,
            from_cache: false,
            uia_calls: 2,
            duration_ms: 4,
        }
    }

    #[test]
    fn preserves_multi_window_refs_and_invalidates_on_ui_event() {
        let mut mgr = SessionManager::new(60, 5000);
        mgr.record_snapshot(Some("sess-a"), &sample_snap("w1", "h1"), None);
        mgr.record_snapshot(Some("sess-a"), &sample_snap("w2", "h2"), None);

        // Both w1 and w2 refs remain accessible in sess-a.
        assert!(matches!(
            mgr.lookup_ref(Some("sess-a"), "@e1", Some("w1")),
            RefLookup::Fresh(_)
        ));
        assert!(matches!(
            mgr.lookup_ref(Some("sess-a"), "@e1", Some("w2")),
            RefLookup::Fresh(_)
        ));

        // StructureChanged on w1 marks only w1 stale; w2 stays fresh.
        mgr.handle_ui_event(UiChangeEvent::StructureChanged {
            window_id: Some("w1".into()),
        });
        assert!(matches!(
            mgr.lookup_ref(Some("sess-a"), "@e1", Some("w1")),
            RefLookup::Stale(_)
        ));
        assert!(matches!(
            mgr.lookup_ref(Some("sess-a"), "@e1", Some("w2")),
            RefLookup::Fresh(_)
        ));

        // WindowClosed removes w1 refs cleanly.
        mgr.handle_ui_event(UiChangeEvent::WindowClosed {
            window_id: "w1".into(),
        });
        assert!(matches!(
            mgr.lookup_ref(Some("sess-a"), "@e1", Some("w1")),
            RefLookup::Missing
        ));
    }

    #[test]
    fn isolates_sessions_and_reuses_visual_state_only_when_clean() {
        let mut mgr = SessionManager::new(60, 5000);
        mgr.record_snapshot(Some("s1"), &sample_snap("w1", "hash-a"), None);
        assert!(matches!(
            mgr.lookup_ref(Some("s2"), "@e1", Some("w1")),
            RefLookup::Missing
        ));

        mgr.record_visual_state(Some("s1"), "w1", "hash-a", Some("f1".into()), Some("d1".into()));
        assert!(mgr.try_reuse_visual_state(Some("s1"), "w1", "hash-a").is_some());
        assert!(mgr.try_reuse_visual_state(Some("s1"), "w1", "hash-b").is_none());

        mgr.handle_ui_event(UiChangeEvent::ActionMutated {
            scope: RefScope::Desktop,
            target_id: Some("w1".into()),
        });
        assert!(mgr.try_reuse_visual_state(Some("s1"), "w1", "hash-a").is_none());
    }
}
