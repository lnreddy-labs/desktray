# DeskTray 14-Scenario Performance Benchmarks

All benchmarks are repeatable and executed directly via:

```bash
cargo test --test benchmarks -- --nocapture
```

The suite (`tests/benchmarks.rs`) runs the **Legacy v0.1 single-action loop** (per-action MCP invocation, per-action LLM decision turn, pre/post AX tree capture, pre/post FrameTray visual verification capture, and post-action verification delay) side-by-side against the **vNext Multi-Action Execution Runtime** (single `desktray_execute_plan` invocation, cached UIA3 / targeted queries, pooled raw Chrome CDP, local postconditions, deterministic recovery, and `VisualPolicy::OnFailure`).

---

## Measured Comparison (14 Scenarios)

| Scenario Group | Mode | Duration (µs) | Model Round Trips | MCP Calls | Screenshots | UIA Calls | Recovery Attempts | Success |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| **S1–S5:** Notepad Open / Read / New Tab / Write / Save | `legacy_v0.1` | 58,116 | 6 | 6 | 8 | 57 | 0 | Pass |
| **S1–S5:** Notepad Open / Read / New Tab / Write / Save | `vnext_plan` | **1,474** | **1** | **1** | **0** | **2** | 0 | Pass |
| **S6–S10:** Chrome Open / Tabs / Close Others / GitHub / Bookmark | `legacy_v0.1` | 78,907 | 6 | 6 | 10 | 9 | 0 | Pass |
| **S6–S10:** Chrome Open / Tabs / Close Others / GitHub / Bookmark | `vnext_plan` | **9,425** | **1** | **1** | **0** | **0** | 0 | Pass |
| **S11–S12:** File Explorer Open / Navigate / Open File | `legacy_v0.1` | 42,908 | 4 | 4 | 6 | 38 | 0 | Pass |
| **S11–S12:** File Explorer Open / Navigate / Open File | `vnext_plan` | **1,187** | **1** | **1** | **0** | **2** | 0 | Pass |
| **S13:** Limited-Accessibility App Adaptive Fallback | `vnext_plan` | **2,915** | **1** | **2** | **0** | **2** | 0 | Pass |
| **S14:** Unexpected App State / Focus Drift Recovery | `vnext_plan` | **742** | **1** | **1** | **0** | **1** | **1** | Pass |

---

## Aggregate Impact (Comparable Workflows S1–S12)

| Metric | Legacy `v0.1` | `vNext` Engine | Reduction / Improvement | Target Met |
| :--- | ---: | ---: | :--- | :---: |
| **Model Round Trips** | 16 | **3** | **-81.3%** (1 planning call per workflow) | Yes |
| **MCP Invocations** | 16 | **3** | **-81.3%** (1 batch plan per workflow) | Yes |
| **Unnecessary Screenshots** | 24 | **0** | **-100.0%** (zero on routine success) | Yes |
| **UIA Calls** | 104 | **4** | **-96.2%** (cached/targeted + pooled CDP) | Yes |
| **Local Runtime Latency** | 179.9 ms | **12.1 ms** | **14.9x faster** (excluding LLM savings) | Yes |
| **Task Success Rate** | 100% | **100%** | All 14 scenarios pass deterministically | Yes |

> Note: On Windows desktop workloads, eliminating 5+ LLM round trips per multi-step workflow saves **5–20+ seconds** of end-to-end wall-clock latency per task, while `IUIAutomationCacheRequest` + persistent MTA worker thread additionally reduces each live UIA3 node traversal from 8–10 cross-process COM calls down to 1 batched IPC call.
