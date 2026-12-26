# ChatX Medical AI Application Plan — MedGemma 2

> Status: research complete, design pending finalization.
> Background: MedGemma-2-26B has been added to the desktop model catalog (`crates/core/config.toml`, commit 0d2dcaa).
> This document answers three questions: **what can be applied**, **how the code architecture should be designed**, and **how the flows should run**.

---

## 1. Research Findings

### 1.1 MedGemma 2 Model Capabilities (released 2026-12-03)

MedGemma 2 is built on the **Gemma 4 architecture** (no architectural changes) and evolves from passive multimodal QA into a **reasoning, tool-calling model for real clinical workflows**. Two sizes:

| | MedGemma 2 E4B | MedGemma 2 26B MoE (A4B) |
|---|---|---|
| Parameters | ~4.5B effective (dense, 42 layers) | 26B total / **3.8B active** (128 experts + 1 shared, 8 active) |
| Input modalities | **text + images (incl. 3D volumes/video frames) + audio** | text + images (incl. volumes/video frames) |
| Context | 128K validated | 128K validated (architecture supports 256K) |
| Target | edge / mobile / laptop | on-prem server / desktop workstation |
| GGUF Q4 size | ~5.6 GB | ~16.4–17 GB |
| Memory needs | single 24GB GPU (BF16); Q4 runs on phones | BF16 needs 80GB+; Q4 needs a ~20GB RAM+VRAM pool |

**New capabilities vs. MedGemma 1/1.5 (directly usable by this project):**

1. **Native medical tool calling** — post-trained on tool-call trajectories: the model proactively decides to call FHIR/SQL queries and Python clinical-calculation code (the MedCalc-Bench workflow: extract case inputs → generate calculation code → execute in a sandbox → feed results back).
2. **Longitudinal EHR/FHIR reasoning** — EHRQA(FHIR) accuracy 95.6 (1.5 scored only 58.0).
3. **Clinical guideline grounding** + structured extraction from medical documents/reports (discharge summaries, lab reports).
4. **Image understanding**: radiology (2D, longitudinal 2D, anatomical localization), histopathology, dermoscopy, fundus, CT/MRI volumes, ECG images, ultrasound, mammography, surgical video.
5. **Clinical audio understanding (E4B only)**: medical dictation/spoken notes, with a ~300M audio encoder (llama.cpp mtmd already has `GEMMA4A` projector support — see §1.3).

**Limitations & compliance (must be designed in):**

- **The license is HAI-DEF Terms, not Apache 2.0**: redistributing weights/derivative models must pass §3.2 use restrictions downstream as an enforceable provision; Google reserves remote restriction rights.
  → Mitigation: ChatX **does not bundle weights**; users download at runtime (accepting the gated HF terms themselves), and the app's EULA/terms pass the use restrictions through (§3.6).
- Google states explicitly: **not for diagnosis or treatment decisions**; outputs require clinician review → product positioning is "health reference assistant"; safety architecture in §4.
- **Quantization degrades medical tokens more than other domains** (community evaluation finding) → offer Q6_K/Q8_0 options on desktop; prefer high precision for critical scenarios (§3.5).

### 1.2 Existing ChatX AI Infrastructure (directly reusable for medical applications)

| Facility | Location | Role in medical applications |
|---|---|---|
| Tool framework (trait/registry/manifest/GBNF grammar constraints) | `crates/agent/src/tools.rs` | Registration + constrained decoding for the medical tool set (calculators, drugs, knowledge base) |
| Permission policies (allow/ask/deny) + mandatory audit log | `apps/cli/src/capabilities/permissions.rs`, `audit.rs` | Tri-state access control for medical data + an un-disableable audit trail |
| Model catalog + resumable download manager | `crates/core/config.toml`, `apps/chat/src/models.rs` | MedGemma E4B/26B entries, mmproj vision files |
| Vision input (mtmd, `MtmdBitmap::from_image_data`) | `crates/agent/src/llama.rs` | Medical image / lab-report image input (GEMMA4V projector supported) |
| Voice loop (Silero VAD → Qwen3-ASR → LLM → matcha TTS) | `crates/voice`, `apps/chat/src/voice_loop.rs` | Medical dictation entry point; E4B native audio input is the future alternative path |
| Context compaction + `search_chats` cross-session memory | `agent_loop.rs`, `sqlite::messages` | Long records / multi-visit history; personal health-profile memory |
| @bot in group chats | `apps/chat/src/lib.rs` (`parse_bot_trigger` → `Cmd::Ask`) | Family group medical assistant, physician Q&A groups |
| 128K long context + `kv_budget_mb` budget | `config.toml` | Whole longitudinal EHR in-window (budget needs raising for medical scenarios) |
| X WASM mini-program runtime (planned) | `x/` | Distribution of medical mini-programs (calculators, first-aid guides, medication lists) |

**Core judgment: ChatX's agent framework is model-agnostic** (tool registration, permissions, audit, grammar constraints, compaction, and voice are all unbound to any specific model). Medical capability should be implemented as an **overlay (profile)**, not as a forked medical branch.

### 1.3 Local Inference Support Status (verified)

- The vendored llama.cpp `525dba565` (2026-12-25) includes `LLM_ARCH_GEMMA4` (`src/llama-arch.cpp:68`) → MedGemma 2 text inference works.
- mtmd includes `PROJECTOR_TYPE_GEMMA4V / GEMMA4UV / GEMMA4A / GEMMA4UA` (`tools/mtmd/mtmd.cpp`) → projector support for vision (incl. video/volume frames) and E4B audio input is in-tree; `LlamaBackend`'s existing mmproj auto-detection (`<stem>.mmproj.gguf`) picks it up as-is.
- Open items: E4B audio input via mtmd audio preprocessing (GEMMA4A) on Metal/Vulkan backends is unverified; the KV budget for 26B MoE Q4 on a 32GB machine (the current `kv_budget_mb=2048` is small relative to a 128K window — medical long-record scenarios need it raised or made model-adaptive).
- Sampling parameters are currently hard-coded (temp=0.8, seed=1234, `llama.rs:587,635`; KV cache fixed at Q8_0) — medical QA benefits from a lower temperature (more deterministic, less divergence); make it per-model metadata (M2+).
- The @bot group-chat path (`ai.rs` `Cmd::Ask`) **deliberately carries no tool manifest**, using only `SYSTEM_BASE` — the medical group assistant (Flow 6) needs the medical persona + manifest wired in there separately; a small self-contained change.
- The X runtime currently exposes only four imports (log/clock/frame-commit/input) with **no LLM access at all** (`x/appsdk`) — medical mini-programs calling AI require new `x_` imports (e.g. `x_ai_query`), scheduled after the X runtime matures (M5).

---

## 2. Application Directions (what can be done)

Ranked by "value × fit with existing facilities × privacy advantage":

| # | Direction | Users | Key model capability | Reused facilities | Priority |
|---|---|---|---|---|---|
| A1 | **Personal health assistant**: symptom triage, medication Q&A, plain-language report interpretation | everyone | medical text QA, tool calling | assistant page, @bot, voice loop | ★★★ |
| A2 | **Medical image understanding**: X-ray/pathology/dermoscopy/fundus QA and draft reports | patients + physicians | vision (GEMMA4V) | mmproj vision path, attachment UI | ★★★ |
| A3 | **Lab-report / discharge-summary structuring**: image/PDF → structured data + abnormal values flagged | chronic-disease management | document understanding, extraction | attachments, X pdfview (future) | ★★★ |
| A4 | **Clinical calculators**: CrCl, BMI, dosage (mg/kg), MAP, GFR, etc. | physicians / students | tool calling + code generation | Tool framework, shell sandbox | ★★☆ |
| A5 | **Medical knowledge RAG**: guidelines, drug labels, textbooks — local KB QA with citations | physicians / students | long context + tools | search tools, SQLite (vector retrieval later) | ★★☆ |
| A6 | **Physician edition (EHR)**: FHIR/SQL record queries, longitudinal history summaries | physicians (local deployment) | native FHIR/SQL tool calling | Tool framework, permissions, audit | ★★☆ |
| A7 | **Medical dictation**: spoken notes → structured documents | physicians | E4B native audio / existing ASR | voice_loop | ★☆☆ |
| A8 | **Private family health assistant**: E2E-encrypted family health group + local medical model | families | all of the above | E2E, P2P, @bot | ★★★ (differentiator) |
| A9 | **Medical mini-programs**: first-aid guides, medication lists, calculators | everyone | — | X runtime (planned) | ★☆☆ (waiting on X) |

**ChatX's unique position in medical AI**: the biggest obstacle to cloud medical AI is PHI (protected health information) leaving the device. ChatX = **local inference (data never leaves the device) + E2E encryption (consultation content visible only to the communicating parties) + P2P (no media server)**. This is the fundamental reason "A8 private family health assistant" can be a differentiating selling point; all medical feature design should revolve around **data sovereignty**.

---

## 3. Code Architecture Design

### 3.1 Design Principles

1. **No fork**: medical capability = an *Assistant Profile* (§3.3) layered on the existing framework; the model-agnostic core (`crates/agent`) sees zero or minimal changes.
2. **Deterministic computation goes through tools, not model mental arithmetic**: the essence of the MedCalc workflow is "model extracts inputs → deterministic execution → results fed back". ChatX already has a complete tool framework + grammar constraints + audit; first-class medical calculator tools are far more reliable than prompt engineering.
3. **Safe defaults**: disclaimers, emergency escalation, and audit are enforced at the profile layer; users cannot disable the audit (consistent with the existing mandatory `audit::install` trail).
4. **Declarative model routing**: capabilities (medical/vision/audio) are catalog metadata; UI and profiles are driven by them, never guessed at runtime (following the D3 "model-driven" decision).

### 3.2 Layering and New Code Locations

```
apps/chat/src/
├── ai.rs                 # existing: SYSTEM_BASE composition → extend to profile composition
├── models.rs             # existing: catalog enumeration → add capability metadata reading
├── medical.rs            # new: medical profile assembly, emergency escalation detection, disclaimer UI
└── ui/…                  # new: medical-mode banner, report-interpretation view (optional)

apps/cli/src/capabilities/
├── medical/              # new: medical tool set (one file per tool)
│   ├── mod.rs            #   default_medical_tools()
│   ├── clinical_calc.rs  #   deterministic clinical calculators (CrCl/BMI/dose/MAP/GFR…)
│   ├── drug_info.rs      #   local drug DB lookup (interactions, dosage, contraindications)
│   ├── guideline.rs      #   medical KB retrieval (RAG, with source citations)
│   └── report_extract.rs #   lab-report structuring (vision+text → JSON)
└── permissions.rs         # existing: default policies for medical tools (ReadOnly→ask to start)

crates/agent/src/
├── tools.rs              # existing: untouched (the Tool trait already expresses medical tools)
├── profile.rs            # new (small): AssistantProfile { persona, tools, guardrails }
└── agent_loop.rs         # existing: untouched (profiles only affect the system prompt + tool registration)

crates/core/config.toml   # catalog entries extended with capability metadata (backward compatible)
```

Dependency direction keeps the existing acyclic convention: `crates/agent ← apps/cli ← apps/chat`.
Medical tools are pure Rust + local data, compiling on every platform (mobile naturally gets text medical capability).

### 3.3 Assistant Profile Mechanism (the core new concept)

Current state: `SYSTEM_BASE` (`apps/chat/src/ai.rs:41`) + capability lines + tool manifest already implement "prompt generated dynamically from the registry" (the capability-true rule). Abstract this into a profile:

```rust
/// crates/agent/src/profile.rs
pub struct AssistantProfile {
    pub id: &'static str,          // "general" | "medical" | …
    pub persona: &'static str,     // base persona (existing SYSTEM_BASE, etc.)
    pub guardrails: &'static str,  // red lines: no diagnosis, emergency escalation, citation requirements…
    pub tool_filter: fn(&ToolRegistry) -> bool, // tools visible to this profile
    pub ui_chrome: Chrome,         // disclaimer banner, emergency button, etc.
}
```

- **Activation (two channels)**:
  1. Model-driven: when a model with `medical = true` metadata is selected (MedGemma), the settings page offers "Medical model detected — enable the medical assistant?" (following the D3 model-driven rule);
  2. Manual toggle: a persistent switch on the settings page (model-independent — Qwen3/Gemma-3 can also use the medical tool set, just with weaker capability).
- **Switching implementation**: the existing `Conversation::set_system` already supports rebuilding the system prompt → a profile switch = rebuilding persona+guardrails+manifest with history preserved (same mechanism as tool-policy switching; reuse the `Cmd::SetToolPolicy` pattern).
- **Medical guardrails essentials** (written into the persona; audit cannot be disabled by the user):
  - Positioning statement: health education and reference assistance, **not a diagnosis or treatment recommendation**;
  - Emergency escalation: red-flag symptoms (MI/stroke/respiratory distress…) → unconditionally advise emergency services (120/911) first, then answer (detection is deterministic keyword matching in `medical.rs`, not relying on the model's self-awareness);
  - Citation requirement: knowledge answers must cite their basis (tool retrieval results / guideline names); when there is no basis, state "uncertain" explicitly;
  - Refusal boundaries: writing prescriptions, final dosage decisions, definitive imaging diagnosis → redirect to clinical care.

### 3.4 Medical Tool Set Design (apps/cli/src/capabilities/medical/)

All implement the existing `Tool` trait, automatically getting: manifest injection, GBNF grammar constraints, tri-state permissions, audit logging, result truncation, and error-feedback self-correction.

| Tool | Form | Default policy | Notes |
|---|---|---|---|
| `clinical_calc` | deterministic Rust function table (action enum, mirroring `computer`/`sculta`) | allow (ReadOnly) | CrCl (Cockcroft-Gault), BMI, body surface area, mg/kg dose conversion, MAP, GFR, due date, Apgar… **The model only extracts case inputs**; computation has zero hallucination. Complex/open calculations can generate Python executed via `shell` (default deny, ask to start) in a sandbox — i.e. the MedCalc workflow |
| `drug_info` | local drug database (SQLite, see §3.5) lookup | allow | By drug name/ingredient: indications, dosage, hepatic/renal adjustment, interactions, contraindications. Returns structured JSON; the model provides the plain-language explanation |
| `guideline_search` | local medical KB retrieval (FTS5 first, vectors later) | allow | guideline/label/textbook excerpts + **source citations** (file name + position) for RAG QA |
| `report_extract` | vision model + structured prompting | ask to start | lab-report image → `{analyte, value, unit, reference range, abnormal}` JSON; abnormal values flagged by deterministic rules (threshold table), not model judgment |
| `ehr_query` (physician edition, later) | FHIR/SQL queries, sandboxed read-only | ask/deny | cashes in MedGemma 2's native tool-calling capability directly; connects to a local FHIR server or a SQLite mock EHR |

**Reuse rather than rebuild**: literature/web queries use the existing `http_request` (domain allowlist); personal health history uses the existing `search_chats` (cross-session memory = a lightweight personal health record); image QA uses the existing mmproj vision path (attachment UI is ready).

### 3.5 Model Catalog & Routing

Catalog entries in `config.toml` extended with capability metadata (backward compatible; string form = no metadata):

```toml
[models.desktop."MedGemma-2-26B"]
url = "…"
mmproj_url = "…"
medical = true          # new metadata: triggers the medical-profile offer
quant_hint = "Q4_K_M"   # medical tasks: prefer Q6_K/Q8_0 (quantization hurts medical tokens more)

[models.android."MedGemma-2-E4B"]   # mobile medical entry (Q4 ~5.6GB, viable on flagships)
…
```

Routing strategy:

- **Routing status quo (important)**: `crates/agent` holds **one active LLM at a time** (the `SELECTED` static, `lib.rs:120-141`); there is no multi-model routing. Therefore M1's "medical mode" = **rebuild the system prompt + filter tools on the same backend** (`set_system` + profile tool filter) — no model switching, no second model load; the smallest possible change. True multi-model routing (medical questions → MedGemma, everyday → Qwen3, in parallel) is a larger change; the seams are `ai.rs::build_backend()` and `SELECTED`; evaluate after M4.
- **Desktop**: 26B A4B (Q4 needs a ~20GB RAM+VRAM pool; runs on 32GB machines) → the medical workhorse; Qwen3/Gemma-3 remain as general/low-memory options.
- **Mobile**: E4B enters the catalog (text+image+audio); 0.6B/1.7B remain as fallbacks.
- **Future**: MedSigLIP (pure classification/retrieval scenarios — Google's recommendation for image classification without text generation), EmbeddingGemma (the embedding model for `guideline_search` vector retrieval).
- **KV budget**: medical long records (longitudinal EHR history) need a larger window than the current `kv_budget_mb=2048`; give medical models a dedicated budget suggestion via model metadata (settings-page hint).

### 3.6 License Compliance (HAI-DEF)

- **Do not ship weights with the app**: runtime download (existing download manager); users accept the gated HF terms themselves → ChatX never copies weights in the distribution chain, avoiding the heaviest part of the §3.1 redistribution obligation.
- Pass use restrictions through in app terms: the EULA/About page notes that MedGemma outputs are governed by HAI-DEF Terms §3.2 and are not for diagnostic use (the product-level counterpart of the §3.3 guardrails).
- If derivative medical models (fine-tuned checkpoints) are ever published, the §3.1 pass-through obligation must be fulfilled (terms copy + Notice file) — listed as an open question; no fine-tuning for now.

---

## 4. Medical Architecture (Safety & Compliance)

### 4.1 Product Positioning

**Health reference assistant, not a medical device.** Three positioning tiers; only the first is in scope:

1. Personal health education / reference assistance (consumer; scope of this plan);
2. Physician workstation assistance (EHR edition; requires clinical validation and deployment-form design — later);
3. Clinical decision support (requires NMPA/FDA registration — out of scope for this plan).

### 4.2 Five Lines of Defense

| Layer | Mechanism | Implementation |
|---|---|---|
| Prompt red lines | profile guardrails (no diagnosis, emergency-first escalation, citations, refusal boundaries) | `profile.rs` + `medical.rs` |
| Deterministic emergency detection | red-flag symptom keywords/regex (chest pain + sweating, stroke FAST, anaphylaxis…) → pinned emergency banner in the UI + system-prompt injection | `medical.rs` (does not rely on model self-awareness) |
| Tool grounding | calculations/drugs/guidelines all go through tools; answers carry sources; the model must declare uncertainty when no tool basis exists | tool set + guardrails |
| UI disclaimer | persistent banner in medical mode: "Reference assistance only, not a diagnosis; in an emergency call 120 immediately" | `ui/` (the i18n framework is already multi-lingual) |
| Audit | every medical tool call lands in the mandatory audit log (existing, un-disableable); medical conversations exportable for physician review | `audit.rs` |

### 4.3 Data Sovereignty (the differentiating architecture)

- All inference is local (existing) → PHI never leaves the device;
- Chat E2E (existing) → family health consultations are visible only to the communicating parties; the signaling server sees only ciphertext;
- Medical KB / drug DB distributed locally (bundled with the app or via signed x-m download) → no telemetry;
- Principle: **no medical feature may introduce a new outbound network path** (the medical use of `http_request` is limited to user-initiated literature lookups, behind the existing domain allowlist + ask policy).

### 4.4 Evaluation (the measurement basis against hallucination)

- Local eval scripts (`scripts/eval_medical.py` or a Rust bin): MedQA subsets, MedCalc-Bench-Verified (the tool-calling workflow), EHRQA(FHIR) (physician edition);
- Quantization comparison: Q4_K_M vs Q6_K/Q8_0 deltas on medical subsets (community finding: medical tokens are more quantization-sensitive) → decides the catalog's default quantization tier;
- Emergency-detection recall tests: red-flag symptom corpora (zh/en/ja…, the i18n framework exists).

---

## 5. Core Flow Designs

### Flow 1: Symptom inquiry → triage (A1, top priority)

```
User: "My father has had chest pain for two days, with cold sweats"
  → medical.rs deterministic detection hits red flags (chest pain + sweating)
  → UI emergency banner pinned ("Call 120 / emergency services now") + escalation instruction injected into the system prompt
  → MedGemma answers: possible causes (non-diagnostic wording), danger-sign checklist,
    "seek immediate care" guidance; tools: none (an emergency must not be delayed by education)
  → non-emergency: structured answer (possible causes / which department / self-care / when to seek care)
    + guideline_search citations + disclaimer banner
```

### Flow 2: Lab report / document interpretation (A3)

```
Attachment upload (existing image.rs thumbnail path; PDFs later via X pdfview)
  → vision model (GEMMA4V mmproj) reads the image → report_extract tool structures it
  → deterministic rules compare against reference ranges → abnormal values flagged (UI table)
  → plain-language model explanation + "please review with your clinician"
  → optional: results stored in the personal health record (search_chats memory / a dedicated table later)
```

### Flow 3: Medication consultation (A1/A4)

```
"Can I take ibuprofen with aspirin? I have renal impairment"
  → drug_info tool looks up both drugs (interaction: additive bleeding risk)
  → clinical_calc tool (if creatinine clearance is needed → dose adjustment)
  → the model synthesizes tool results: interaction mechanism, renal-adjustment principles,
    "follow your physician/pharmacist for actual medication decisions"
  → fully audited (medication query records exportable for physician/pharmacist review)
```

### Flow 4: Physician edition EHR (A6, later)

```
Physician's local (or LAN) FHIR server
  → MedGemma 2 native tool calling: generates FHIR Search / SQL
  → ehr_query tool (read-only, sandboxed, ask to start) executes → results fed back
  → longitudinal history summary (128K window directly in-context, compaction as backstop)
  → discharge-summary drafting (DischargeMe-style tasks) → physician review & sign-off (human-in-the-loop)
```

### Flow 5: Medical dictation (A7, later)

```
Path A (existing): voice loop VAD → Qwen3-ASR → MedGemma structures into a medical record
Path B (E4B native): mtmd GEMMA4A audio projector feeds audio directly into the model (unverified, §1.3)
Output: chief complaint / history-of-present-illness / past-history structured draft → physician edits
```

### Flow 6: Family group medical assistant (A8, the differentiator)

```
Family group @bot (existing chat path) + medical profile
→ E2E encryption: health discussions visible only to family members
→ elder chronic-disease reminders / medication lists (future X mini-programs: med check-in, emergency card)
→ local inference: the family medical assistant works even offline (P2P, no server dependency)
```

---

## 6. Roadmap

| Milestone | Contents | Depends on | Size |
|---|---|---|---|
| **M0 ✓** | MedGemma-2-26B in the desktop catalog | — | done |
| **M1 Medical profile** | `profile.rs` + medical guardrails + deterministic emergency detection + UI disclaimer banner + settings toggle; E4B into the mobile catalog | M0 | small (1–2 weeks) |
| **M2 Medical tool trio** | `clinical_calc` + `drug_info` (local drug DB data) + `guideline_search` (FTS5 KB); @bot group-chat medical persona; eval scripts v1 | M1 | medium |
| **M3 Imaging & reports** | report_extract (vision) + lab-report interpretation UI + 26B Q6/Q8 quantization comparison + kv_budget medical guidance | M2 | medium |
| **M4 Physician edition** | ehr_query (FHIR/SQL sandbox) + longitudinal history summaries + dictation flow; E4B mobile medical capability validation | M3 | large |
| **M5 Ecosystem** | medical mini-programs (X runtime: emergency card, medication lists; needs new `x_ai_query` imports) + vector RAG (EmbeddingGemma) + quantization-tier tuning | X lands | depends on X |

**M1 is the minimal value loop**: changes concentrate in `apps/chat` (profile assembly + UI) and `crates/agent` (one small file), leaving the framework core untouched, yet deliver "select MedGemma → medical assistant mode → emergency escalation + disclaimer + audit" end to end.

---

## 7. Risks & Open Questions

1. **HAI-DEF license pass-through**: not distributing weights + EULA pass-through is the baseline; if derivative medical models are ever distributed, legal must confirm the §3.1 obligations (open).
2. **Quantization vs. medical accuracy**: Q4 hurts medical tokens more → M3 runs the Q4/Q6/Q8 comparison before fixing the catalog default tier (open).
3. **E4B audio input**: mtmd GEMMA4A availability on Metal/Vulkan backends is unverified (open; spike before M4).
4. **26B on consumer desktops**: Q4 needs a ~20GB pool; 16GB machines cannot run it → catalog hints per platform/memory; E4B as the low-spec medical entry (planned for mobile; consider for desktop too).
5. **Hallucination & liability boundaries**: tool grounding + citation requirements + audit are the engineering backstop, but product copy must avoid any "diagnosis" promise; emergency-detection recall needs corpus evaluation (M2).
6. **Regulation**: no device-registration requirement under the consumer (wellness) positioning; the physician edition (A6) requires a target-market regulatory assessment (NMPA/CE/FDA) before landing (open).
7. **KB data sources & licensing**: copyright for local distribution of drug labels and guidelines (open; fix data sources before M2 — prefer open-licensed data, e.g. DrugBank's open portion / WHO guidelines / self-authored public-domain content).