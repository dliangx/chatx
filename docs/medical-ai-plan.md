# ChatX Medical Diagnostic Agent — Design & Implementation Plan (V3)

> 中文译本 (Chinese translation): [`medical-ai-plan-cn.md`](medical-ai-plan-cn.md) — faithful equivalent; **update both files together / 两文件须同步更新**。

a quantified **Dynamic Human State-Space Model (DHSSM)**, a **Medical Knowledge Graph (MKG)**, and a **pharmacology reasoning chain**.

---

## 1. Capability baseline

### 1.1 MedGemma 2 (released 2026-12-03, on Gemma 4 architecture)

| | MedGemma 2 E4B | MedGemma 2 26B MoE (A4B) |
|---|---|---|
| Parameters | ~4.5B effective (dense, 42 layers) | 26B total / **3.8B active** (128+1 experts, 8 active) |
| Input | text + images (incl. 3D volumes/video frames) + **audio** | text + images (incl. volumes/video frames) |
| Context | 128K validated | 128K validated (architecture supports 256K) |
| Target | edge / mobile / laptop | workstation / on-prem server |
| GGUF Q4 | ~5.6 GB | ~16.4–17 GB |

Capabilities this project uses directly: **native medical tool calling** (post-trained on tool-use trajectories: FHIR/SQL queries, Python clinical calculations — the MedCalc workflow), EHRQA(FHIR) 95.6 (vendor claim; vs 58.0 for 1.5 — to be verified in `medical-test-cases.md`), guideline grounding, document extraction (discharge summaries, lab reports), image understanding (radiology 2D/longitudinal/localization, histopathology, dermoscopy, fundus, CT/MRI volumes, ECG, ultrasound, mammography, surgical video), clinical audio (E4B only).

Constraints designed around: **HAI-DEF license** (not Apache; redistribution passes HAI-DEF Terms §3.2 use restrictions downstream → we never bundle weights, users download at runtime; app terms pass restrictions through); **quantization hurts medical tokens more than other domains** (offer Q6/Q8 tiers; the earlier MedGemma 1.5 discussion in the DB also flagged a q4_0 overfit issue → prefer Q4_K_M-class or higher, verify per milestone); **officially not for diagnosis/treatment decisions without clinician review** → this is exactly what the regulatory gate (§6) addresses; the entity's outputs carry confidence + evidence + audit so review is possible *by design*.

### 1.2 ChatX infrastructure inventory (what exists, what's new)

| Capability | Status | Where |
|---|---|---|
| Local LLM inference (llama.cpp/GGUF, Metal/Vulkan/CPU) | ✅ exists | `crates/agent/src/llama.rs` (GEMMA4 arch + mtmd GEMMA4V/GEMMA4A projectors verified in vendored llama.cpp `525dba565`) |
| Tool framework (trait/registry/manifest/GBNF grammar-constrained calls) | ✅ exists | `crates/agent/src/tools.rs` |
| Tri-state permissions + mandatory audit log | ✅ exists | `apps/cli/src/capabilities/permissions.rs`, `audit.rs` |
| Model catalog + resumable downloads (hf-mirror allowlisted) | ✅ exists | `crates/core/config.toml`, `apps/chat/src/models.rs` |
| Vision input (mmproj auto-detect, pure-Rust decode → mtmd) | ✅ exists | `crates/agent/src/llama.rs` |
| Voice loop (Silero VAD → Qwen3-ASR → LLM → sentence-streaming TTS) | ✅ exists | `crates/voice`, `apps/chat/src/voice_loop.rs` |
| Context compaction + `search_chats` cross-session memory | ✅ exists | `agent_loop.rs`, `sqlite::messages` |
| E2E encryption, P2P, local SQLite, ed25519 device identity + signing | ✅ exists | `crates/core`, `crates/sqlite`, `signaling` |
| X WASM mini-program runtime | 🟡 P0 smoke | `crates/wasmhost`, `x/` |
| **Medical Knowledge Graph (MKG)** | ❌ new | `crates/mkg` (§3.1) |
| **DHSSM state engine** | ❌ new | `crates/dhssm` (§3.2) |
| **PHR three lists + care-plan engine** | ❌ new | §3.9, §3.10 |
| **Pharmacology DB + chain** | ❌ new | data + `crates/mkg` (§3.3) |
| **Anatomical model & registration** | ❌ new (staged) | §3.4 |
| **Vascular imaging pipeline (CTA segmentation/quantification)** | ❌ new (staged) | §3.7 |
| **Diagnostic report & responsibility closure** | ❌ new | §3.5 |
| **Genomic layer (variants, PGx, inheritance patterns)** | ❌ new | §11 |

The framework layers stay model-agnostic: MKG/DHSSM/pharmacology are exposed as **first-class tools** through the existing `Tool` trait — they automatically get manifest injection, grammar-constrained calling, permissions, audit, truncation, and error-feedback self-correction.

---

## 2. Target architecture: six systems on ChatX

The conversations' six-system framing, mapped onto ChatX:

```
┌────────────────────────────────────────────────────────────────────────┐
│ L0 INTAKE (sensing)                                                   │
│  structured inquiry flow (§3.6) · voice loop (VAD→ASR) · image attach    │
│  (mmproj vision) · vitals time-series ingest · wearable/EHR (later)      │
├────────────────────────────────────────────────────────────────────────┤
│ L1 STATE & KNOWLEDGE (the new infrastructure — the real work)            │
│  ┌──────────────┐ ┌──────────────┐ ┌──────────────┐ ┌───────────────┐  │
│  │ MKG (S1)     │ │ DHSSM (S3/S4)│ │ Pharmacology │ │ Anatomical    │  │
│  │ disease-sym- │ │ x(t), dx/dt= │ │ chain (§3.3):│ │ model & reg.  │  │
│  │ ptom-drug-   │ │ f(x,u,θ),    │ │ drug-target- │ │ (§3.4, staged)│  │
│  │ gene, evidence│ │ thresholds,  │ │ tissue-PK/PD │ │               │  │
│  │ sources       │ │ trajectories │ │              │ │               │  │
│  └──────────────┘ └──────────────┘ └──────────────┘ └───────────────┘  │
│  all local (SQLite-backed), all versioned, all auditable                 │
├────────────────────────────────────────────────────────────────────────┤
│ L2 REASONING (S2/S3)                                                    │
│  MedGemma 2 = hypothesis generator + narrator over grounded structure:    │
│  multimodal evidence fusion → MKG-constrained diagnostic chains →         │
│  DHSSM risk trajectories → treatment decision (guideline + pharmacology) │
├────────────────────────────────────────────────────────────────────────┤
│ L3 OUTPUT (S5 + responsibility closure)                                   │
│  explainable diagnostic report: reasoning chain + evidence + confidence   │
│  + digital signature (ed25519, existing device identity) + timestamp +    │
│  decision log; trajectory visualization (X runtime / Bevy 3D)             │
├────────────────────────────────────────────────────────────────────────┤
│ L4 GOVERNANCE                                                              │
│  permissions (existing tri-state) · mandatory audit (existing) · red-flag  │
│  emergency detection (deterministic) · deployment mode gate (autonomous vs │
│  review-required, §6) · HAI-DEF/license compliance                        │
└────────────────────────────────────────────────────────────────────────┘
```

The six systems from the conversations map as: **S1 MKG** = L1; **S2 multimodal perception & diagnosis** = L0+L2; **S3 dynamic treatment decision** = L2 (DHSSM + pharmacology + guidelines); **S4 risk prediction & early warning** = L1 DHSSM + L2 trajectories; **S5 explainability** = L3; **S6 self-learning** = KB update pipeline (literature ingestion → MKG growth, §6 Phase 1) — note: *knowledge* updates continuously; *model weights* do not train on-device (HAI-DEF + no on-device training); weight updates come from upstream model releases or offline fine-tune cycles (§8 risk 1). The genomic layer (§11) cuts across these systems: S1 (MKG gene nodes + variant store), S3 (PGx checks in the pharmacology chain), S4 (inheritance patterns and PRS as DHSSM priors).

---

## 3. Core component designs

> Convention: each component is expanded as **Overview** (positioning & role) → **Contents** (what it contains: data/tools/staging) → **Implementation** (how: schemas/modules/algorithms/data flow).

### 3.1 Medical Knowledge Graph — `crates/mkg` (S1)

**Overview**: S1 knowledge foundation, the "symbolic structure" half of neuro-symbolic reasoning — the MKG provides *grounded structure* (every chain edge carries an evidence citation); MedGemma 2 provides hypothesis generation, narrative, and gap detection. Value: diagnostic reasoning has traceable structure instead of free-form model association; **no unreviewed edge ever enters the weighted graph**.

**Contents**:
- **Storage**: SQLite (existing sqlx-sqlite stack — **no Neo4j, no new DB dependency**), separate from patient-data `messages.db`, installed as `mkg.db` from a signed seed pack (full pipeline: tech solution §3.1). Tables: `nodes(id, type, label, terminologies)` where type ∈ {anatomical_structure, disease, symptom, sign, examination, drug, target, gene, variant, pathway, tissue}; `edges(src, dst, relation, weight, evidence_id)` where relation ∈ {causes, produces, indicates, contraindicates, targets, inhibits, located_in, part_of, treats, interacts_with}; `evidence(id, source, citation, url, extracted_by, reviewed)`; `mkg_meta` (active `kb_version`, pack sha256, source-license manifest). The client holds only a reviewed read-only snapshot; the extraction review queue `review_queue` exists only on the upstream build side, never in the client.
- **Content sources** (licensing is a decision gate, §5):

| Source | Content | License status |
|---|---|---|
| MeSH (NLM) | disease/anatomy descriptors | free |
| CPubMed-KG | Chinese disease-centered triples (symptoms, drugs, examinations, …) | CC-BY-ND (platform announcement says commercial use supported; download/API entry requires login/registration — follow the platform's latest terms) |
| MONDO / HPO | disease ontology, human phenotype ontology | CC BY 4.0 / attribution required and content must not be altered |
| DrugCentral / ChEMBL | drug-target-mechanism, interactions | CC BY-SA 4.0 / CC BY-SA 3.0 (share-alike on redistribution) |
| WHO guidelines, ATC/DDD | treatment pathways, drug classification | verify license per guideline; include only content whose license permits redistribution |
| National formulary / labels | dosage, contraindications | jurisdiction-dependent |
| SNOMED CT / UMLS | full terminology coverage | **membership/license required — decision gate; not in the redistributable client pack** |
| PrimeKG-Plus / OptimusKG / KRAKEN | integrated biomedical association graphs (upstream reference) | data and upstream-source licenses apply individually; upstream curation input only, never shipped whole |
| Literature extraction | relations MedGemma 2 pulls from open-access papers (PMC-OA style) | upstream MedGemma output + human review queue; the client never extracts |

- **Tools exposed**: `mkg_query` (chain lookup), `mkg_explain` (supporting/contradicting chains) — full contracts in the §3.12 master table.

**Implementation**:

```
crates/mkg/
├── schema.rs     # node/edge type enums — type/relation are fixed sets, compile-time checked
├── store.rs      # read-only nodes/edges/evidence/mkg_meta query + seed-pack install (sqlx; review_queue lives on the upstream build side only)
├── query.rs      # WITH RECURSIVE CTE multi-hop chain queries (mkg_query backend: symptom → disease → drug → target)
├── explain.rs    # supporting/contradicting chain assembly (mkg_explain backend)
└── seed/         # build_mkg.py output import (MeSH/DrugCentral/WHO subsets + manifest signatures); full pipeline: tech solution §3.1 (upstream offline production → signed seed-pack distribution → client read-only query)
```

- **Graph queries**: `WITH RECURSIVE` CTE multi-hop chains — no graph database, SQLite suffices (§2 selection discipline).
- **Extraction pipeline & review queue (S6 loop, upstream governance)**: MedGemma-assisted literature relation extraction (constrained decoding yields `{src, dst, relation, citation}` candidates) → candidate edges land in the **upstream build-side** `review_queue(id, src, dst, relation, evidence_id, status(pending/approved/rejected), reviewer, decided_at)` → human review (clinical governance structure, §9.1) → **only approved edges enter the next seed pack**; rejection reasons feed back as few-shot examples for the extraction prompt (the learning loop starts here). The client never extracts, reviews, or promotes edges.
- **Gap detection**: the model states "the graph has no edge for X" → the client records the gap in a local outbox, and upstream turns it into a `review_queue` candidate — demand-driven graph growth.
- **Edge weights**: weight is data (versioned, auditable), initial 1.0, adjusted by review outcomes and outcome feedback (§10.8) — never hardcoded in logic.

### 3.2 DHSSM — `crates/dhssm` (S3/S4, the quantified state model)

**Overview**: The user's core insight — a disease is not a dependency edge but a **trajectory in a quantified state space**. Five roles: ① **Risk trajectories** — scattered vitals/labs/imaging variables → per-patient time series → onset-window prediction; longitudinal growth rates (aneurysm mm/yr, eGFR slope) are often more clinically meaningful than any single measurement; ② **Mechanism explanation** — driving paths answer "why did I get sick", generated from fitted coefficients + MKG mechanism edges, not free-form LLM prose; ③ **Decision support** — the quantitative basis for drug_recommend and the care-plan engine (target state + intervention triggers, §3.10); ④ **Auditability** — every threshold/coefficient is versioned data, the S5 foundation; ⑤ **Sovereignty** — the app runs parameters, never trains on-device. Design in two layers, deterministic-first:

**Contents** (two-layer design, deterministic-first):
- **Layer 1 — deterministic state engine (buildable now, fully auditable)**: per-patient state vector `x(t) = [BP_s, BP_d, HbA1c, CRP, BMI, Stress, Sleep, SpO2, Age, Smoking, Activity…]` (the conversations' standardized variable table), stored as time series in SQLite (`states(patient_id, var, value, unit, t, source)`); dynamics = explicit rule equations + critical thresholds, `dx/dt` approximated by **hand-set** linear/SEM-style coefficients (versioned parameter TOML; fitting belongs to Layer 2). Threshold examples (e.g. `BP≥140 ∧ CRP≥10 ∧ BMI≥25`) are placeholders for illustration only — **not shippable rules** until cleared by clinical governance (§9.1); trend operators (derivatives, moving averages, inflection detection) → risk trajectory + onset-window prediction; per-patient θ (metabolic rate, inflammation sensitivity) estimated from the patient's own history (Bayesian update / least squares — pure Rust, no on-device training framework). Every threshold and coefficient is **data, versioned and auditable** — this is what makes the entity's reasoning reviewable (S5) and attributable (§3.5).
- **Layer 2 — fitted dynamic models (offline, Phase 1+)**: nonlinear dynamics (LSTM/SEM/Bayesian state-space) fitted **offline** on open longitudinal data (NHANES public; MIMIC-IV via PhysioNet credentialing; Framingham/UK Biobank by application), exported as parameter files the app applies. The app *runs* models, never trains them on-device — consistent with local-first, HAI-DEF, and the "no medical data leaves the device" sovereignty story.
- **Output contract**: `dhssm_predict(patient, horizon)` → `{risk_score, onset_window, driving_paths: [(variable → mechanism → outcome)], intervention_points[]}` — the driving paths are the "why did I get sick" mechanism explanation, not free-form LLM prose.
- **Tools exposed**: `dhssm_track` (writes the state time series: vitals/labs/imaging quantitative variables), `dhssm_predict` — ordinary registry entries: automatic manifest injection, tri-state permissions, mandatory audit, grammar-constrained calls, error-feedback self-correction (§2: the framework layer stays model-agnostic).

**Implementation** (leaf crate; dependency direction `crates/{mkg,dhssm} ← apps/cli`, no reverse dependency on apps):

```
crates/dhssm/
├── schema.rs      # state-variable definitions (name/unit/normal range/type) — itself data
├── store.rs       # states table I/O (sqlx migrations; static encryption as existing)
├── dynamics.rs    # L1: rule equations + threshold evaluation + trend operators (derivatives/moving averages/inflection points)
├── estimate.rs    # per-patient θ: Bayesian update / least squares (pure Rust, no training framework)
├── trajectory.rs  # risk trajectory + onset window + driving-paths assembly
├── predict.rs     # dhssm_predict output contract
└── params/        # Layer-1 versioned TOML coefficient/threshold files (include! into the binary); Layer-2 fitted params ship as signed TOML packs via the data-pack channel, not compiled into the binary
```

- **L2 fitting pipeline (`scripts/fit_dhssm.py`, Phase 1+)**: input = open longitudinal data (NHANES public cohorts; MIMIC-IV/Framingham/UK Biobank behind the G3 gate §5); method = L1 linear/SEM coefficient fitting (per cohort) + threshold calibration (clinical priors → review queue), L2 nonlinear state-space (per organ pathway); output = parameter TOML + manifest signature → signed increments via the data-pack download channel (model/knowledge packs, not x-m; x-m distributes miniapps only); validation = held-out longitudinal onset-window prediction + clinician-rated plausibility (M2 exit criteria); environment pinned with uv/lockfile for reproducibility.
- **Integration points** (cross-cutting, no new infrastructure): imaging quantitative variables enter the state vector (§3.7 decision 3); PRS/genetic priors (§11) as static priors; outcome capture (§10.8) feeds calibration; the care-plan engine builds on trajectories (§3.10). **Validation**: risk numbers are presented as "indicators" until L2 validation passes, as "predictions" only after (§8-5).

### 3.3 Pharmacology reasoning chain (S3)

**Overview**: S3 treatment decisions — translating "where is the lesion" into "which drug, what dose, when, how to monitor". Deterministic parts are computed in Rust (auditable, zero hallucination); MedGemma narrates and handles open-ended cases.

**Contents**:
- **Data**: drug–target–tissue mappings (DrugCentral/ChEMBL), PK parameters (clearance, half-life, tissue penetration), DDI matrix, guideline antibiotic tables (the lung-parenchyma table from the conversation becomes a seeded example), PGx genotype rules (§11.2).
- **Tool** `drug_recommend`: `{location/tissue, infection type?, patient factors (renal/hepatic function, age, allergies, current meds)} → [{drug, dose, route, timing, expected tissue concentration, mechanism, side-effect risk, monitoring}]` — each recommendation cites its evidence (guideline + PK source + DDI check).

**Implementation**:

```
lesion location → tissue type → perfusion/metabolism → drug distribution (PK/PD)
   → target activation → executable recommendation
```

- The six-step chain is data + one tool; the DDI matrix / antibiotic tables / PGx rules are all versioned data (same pattern as §3.2 `params/`), never hardcoded in logic.
- Recommendation output classes (OTC / prescription-drug information / actual prescribing) **carry the prescription boundary structurally** (§10.7), not as a disclaimer footer.
- Deterministic parts (DDI check, renal dose adjustment) are computed via `clinical_calc` (§3.11); the model narrates and handles open-ended cases.

### 3.4 Anatomical model & registration (S2, staged — the hardest problem)

**Overview**: S2 spatial foundation. The conversations correctly rank image-to-model registration (pose/respiration/scale/multimodality) as the hardest component — staged honestly, each stage with its own gate and fallback.

**Contents** (staged):

- **Stage A (Phase 1): 2D localization** — MedGemma 2 vision reads attached images; `report_extract` produces structured findings with 2D annotation (region labels from MKG anatomical nodes: "right lower lobe, posterior segment"). No 3D registration; anatomical *semantics* come from the MKG's `part_of` hierarchy (lobe → segment → subsegment), solving the conversations' "anatomical semantics unclear" difficulty via standardized naming.
- **Stage B (Phase 2): offline 3D** — open anatomical models (3D Slicer sample data, Visible Human-derived datasets — license check) + ITK/Elastix registration run **offline** (Python pipeline in `scripts/`), producing per-patient anatomical coordinate outputs the app consumes as data.
- **Stage C (Phase 3+): in-app registration** — only if Stage B proves the clinical value; the 3D view is rendered in-app by Bevy (real-time; mask→mesh, MPR/CPR reformation) for lesion-in-context visualization.

**Implementation**: Stage A = MedGemma vision reading + `report_extract` structuring + MKG `part_of` hierarchy for anatomical semantics; Stage B = `register_3d.py` offline ITK/Elastix → per-patient anatomical coordinate artifacts (TRE gate G-B, §12.4); Stage C = Bevy in-app rendering (tech-solution §9). Fallback: registration failure → 2D claims only (§12.4).

### 3.5 Explainable report & responsibility closure (S5 + liability)

**Overview**: S5 explainability + responsibility closure — every diagnostic output is a traceable, auditable, attributable **report object**, not prose; built on existing machinery, not new crypto.

**Contents**: Every diagnostic output is a **report object**, not prose:

```
report = {
  patient_summary, chief_complaint, intake_findings,
  reasoning_chain: [ {step, evidence_ids[], mkg_paths[], confidence} ],
  differential: [ {diagnosis, probability, supporting[], contradicting[]} ],
  dhssm_trajectory: {risk_score, onset_window, driving_paths},
  treatment_plan: {drug recommendations with PK evidence, monitoring},
  red_flags: [...], disclaimers,
  signature: ed25519(device_key), timestamp, audit_log_ref
}
```

- The **ed25519 signing infrastructure already exists** (device identity, X plugin signing) — reports are signed, timestamps recorded, decision logs referenced → the conversations' "完整责任闭环" (traceable, auditable, attributable) is built on existing machinery, not new crypto. Note: the current audit log is best-effort plain JSON-line append (`apps/cli/src/capabilities/audit.rs`) with no hash chain or tamper-evidence; "responsibility closure" needs a hash-chain + periodic sealing design before Phase 0 (§9.3), otherwise it is only a traceable log.
- Rendered as: chat message (existing bubble compositor + Typst math for formulas), exportable PDF (X pdfview or a report renderer), trajectory charts (X mini-program canvas / Plotly-equivalent offline).
- Confidence + "requires review" markers are structural fields, not vibes — deployment mode (§6) decides whether a human signs off.

**Implementation**:
- `reports` table (migration): `reports(id, patient_id, kind, object_json, signature, device_key, timestamp, audit_log_ref, model_version, kb_version)` — the whole report object stored and signed; audit log cross-referenced.
- ed25519 signing reuses device identity (existing machinery, not new crypto); deployment-mode gate = scenario × jurisdiction → autonomous/review-required decision table (versioned data), enforced by `apps/chat/medical.rs` at report assembly — review-required mode forces the "requires review" field and opens the physician co-sign path.
- Render paths share the same report object: chat bubble + Typst math, PDF export, trajectory charts — rendering differences produce no content differences.

### 3.6 Intake: structured inquiry flow

**Overview**: S2 intake entry — clinical-pathway-template-driven guided inquiry; the model decides "what to ask", the deterministic layer backstops (red flags in front of the model, never relying on model self-awareness).

**Contents**:
- Guided inquiry driven by clinical pathways (WHO/NICE-style templates as MKG data): the entity asks the next question based on current evidence state (MedGemma 2 tool-calling over `mkg_query` decides what's missing: "no SpO2 → ask/check").
- Voice intake reuses the existing loop (VAD → ASR → text); E4B's native medical audio input (GEMMA4A) is the future upgrade path (unverified on Metal/Vulkan — spike before Phase 1 end).
- Deterministic red-flag detector stays: hard-coded keyword/regex layer *in front of* the model, never relying on model self-awareness.

**Implementation**:
- `inquiry_next` contract: `{state?, complaint?}` → next question/check suggestion; templates (WHO/NICE style) are versioned MKG data (§3.1); inquiry progress = evidence state machine (which slots are filled → what's missing).
- `red_flag_scan`: `{text}` → `{hits: [{rule, severity, action}]}`; corpus is versioned data, recall is an M1 exit criterion (§6); a hit → emergency response flow (F7') **fires mandatorily, bypassing model self-awareness**. The mandatory path is a deterministic pre-scan intercept in the `apps/chat/src/ai.rs` actor before entering `agent_loop` (the `Cmd::Send`/`VoiceTurnStream` entry), not an ordinary Tool call; the same-named Tool is only for in-conversation re-checks. `Cmd::Ask` (@bot) also passes the pre-scan but gets only a read-only tool subset (`mkg_query`, `clinical_calc`) — no write tools and no `drug_recommend`.
- Full contracts in the §3.12 master table.

### 3.7 Vascular imaging pipeline — CTA segmentation, reconstruction, quantification (S2 extension, staged)

**Overview**: Vascular analysis (coronary CTA, aortic/carotid/peripheral CTA/MRA) is a **different computational species** from everything above: it needs voxel-level segmentation and morphometry. Neither MedGemma 2 nor any LLM provides that — the model's "volume" input is sliced frames (§1.1), and a language model cannot do morphometry. Per the project's founding principle (deterministic computation goes through tools/pipelines; the model narrates), the vascular track is an **offline ML pipeline → Rust quantification tools → model narration**, staged exactly like §3.4:

- **V-A (Phase 1, no device claims): 2D reads + deterministic measurement assist** — CT/MR slices enter as mmproj frames; MedGemma does systematic slice reading (test-case H pattern), `report_extract` structures findings with MKG anatomical labels. Quantification is **arithmetic only**: `vasc_measure` computes stenosis % from radiologist-reported or manually-calipered diameters, calcium burden from reported Agatston scores, aneurysm diameters from given measurements, nodule sizing per Lung-RADS criterion data (§10.5). No auto-segmentation, no auto-claims.
- **V-B (Phase 2+, partnership-gated): offline segmentation + reconstruction** — `scripts/segment_vessels.py` (same offline pattern as `register_3d.py`): TotalSegmentator-class pretrained segmenters + nnU-Net-derived models fine-tuned on public coronary/aortic CTA collections and MICCAI challenge training data (license check → **G8**). Outputs are **data artifacts** the app consumes: vessel masks/centerlines, MPR/CPR/MIP reformat slices, quantification tables (diameter/area stenosis % + length, plaque character by HU threshold — deterministic, calcified vs non-calcified burden, aneurysm diameter, Agatston score). GPU-heavy work stays offline (§12.2 compute rationale); the app never segments on-device.
- **V-C (Phase 3+, regulatory-gated): claims** — automated stenosis detection / FFR-CT-class functionality is prescription device software (NMPA Class III in China; FDA pathway abroad) → ships only behind the deployment-mode gate (§6) inside physician-edition deployments. The consumer tier stays at measurement/education + referral (§10.7 tier split applies per organ pathway).

**Implementation** (design decisions):

1. **Segmentation is not an LLM job** — dedicated vision models do the voxels; MedGemma's roles are narration, report structuring, and hypothesis generation over the quantified findings (same neuro-symbolic split as §3.1).
2. **Cardiac motion is a data constraint, not a software fix** — clinical coronary CTA is ECG-gated; the pipeline reads gating metadata from DICOM tags and **flags non-gated/free-breathing acquisitions structurally** (motion artifact → false stenosis is the classic failure). Ties to §12.2 registration difficulty #2.
3. **Imaging variables enter the DHSSM state vector** — quantified organ/vascular variables (max aortic diameter, eGFR slope, nodule size, calcium burden) are stored as time series in the §3.2 `states` table → organ-specific trajectories, onset windows, and "why-disease" mechanism explanations work for vascular/organ pathways with no new infrastructure. Longitudinal growth rates (aneurysm mm/year, eGFR slope) are often more clinically meaningful than any single measurement.
4. **Quantitative claims are gated per pathway** — every number shown to a user carries pipeline version + evidence row (§3.1) + a "requires radiologist review" marker until that pathway's regulatory gate resolves (the §12.4 pattern: G-A/G-B already do this for localization/registration).

### 3.8 Organ-specific pathways — the organ matrix (depth is a decision, not an oversight)

**Overview**: The document is organ-agnostic **by design** (§9.7: one end-to-end pathway beats horizontal coverage). Organs enter through three generic channels — MKG `anatomical_structure` nodes (§3.1), Stage A 2D localization (§3.4), deterministic scoring in `clinical_calc` (§10.5). This matrix makes per-organ depth an explicit decision; **at most one organ pathway goes deep per phase** (Phase 0: respiratory — already the bounded scenario, §6; Phase 2+: coronary/vascular candidate, §3.7). Everything else stays on generic channels: read + score + refer.

| Organ | Primary modalities | Generic channels (all organs) | Organ-specific additions | Depth / phase |
|---|---|---|---|---|
| **Lung** | LDCT, chest X-ray, spirometry | ✓ | nodule pathway: Lung-RADS as versioned criterion data (§10.5); emphysema/airway quantification rides the V-B offline pipeline | **deepest** — Phase 0 scenario + Phase 1+ screening entry (§10.3) |
| **Heart (coronary)** | coronary CTA, ECG, echo | ✓ | §3.7 vascular track (V-A→V-B); ECG/echo read as reports/text only in the consumer tier; quantitative echo is vendor-locked → physician edition | Phase 2+ candidate, G8-gated |
| **Heart (electrical/valvular)** | ECG, echo | scoring: NYHA, CHA2DS2-VASc via `clinical_calc` (§10.5) | automated ECG interpretation = device software; consumer tier = report reading + education only | scores Phase 1; interpretation physician-edition |
| **Liver** | CT/MRI, elastography, labs | ✓ | FIB-4/fibrosis scores via `clinical_calc`; PDFF steatosis quantification = offline research-grade (physician edition) | scores Phase 1 |
| **Kidney** | CT, labs (SCr) | ✓ | eGFR/CrCl calculators (test-case category D); CT volumetry rides the V-B pattern | scores Phase 0/1 |
| **Brain** | CT (hemorrhage), MRI | ✓ | hematoma-volume measurement = V-B pattern; stroke scales = physician edition | reads Phase 1+, quantification Phase 2+ |
| **Vessels (aorta/carotid/peripheral)** | CTA/MRA, ultrasound | ✓ | aneurysm diameter + growth rate, IMT — longitudinal variables in the DHSSM state vector (§3.7 decision 3); carotid US is vendor-format → out of scope | V-B pattern, Phase 2+ |

Boundary rules: organ-specific **quantitative claims** follow the same tier split as §10.7 (consumer = education/measurement/reference; diagnostic authority = physician edition); per-organ validation cohorts are additional institutional cost (§12.1) — one more reason for the one-pathway-per-phase discipline.

### 3.9 PHR three lists & the personal health record (longitudinal backbone)

**Overview**: The medical process is keyed by three lists — problem list, medication list (current + past), allergy list; everything downstream keys off them: DDI checks need the medication list, contraindication checks need allergies + problems, DHSSM risk needs the problem list as priors (§10.1). The PHR is the cross-encounter longitudinal backbone; DHSSM states are one component of it, not the whole record.

**Contents**:
- **Three lists**: problems (label/onset/status), medications (current + past: drug/dose/route/start-stop), allergies (allergen/reaction/severity) — first-class SQLite structures, not JSON blobs; **no model tools** — maintained by Rust-internal hooks on `inquiry_next`/`report_extract`/`dhssm_track`, and the model never writes them directly.
- **PHR aggregation**: problems, medications, allergies, lab/imaging history, encounter summaries — all keyed by patient profile.
- **Asynchronous evidence integration**: real care arrives out-of-band (symptoms today, labs in 3 days, imaging next week) → "new evidence arrived → reassess → notify user" workflow.

**Implementation**:
- Tables: `phr_problem(id, patient_id, label, code, onset, status(active/resolved), source)`, `phr_medication(id, patient_id, drug, dose, route, status(current/past), started, stopped, source)`, `phr_allergy(id, patient_id, allergen, reaction, severity, verified)`.
- Write path unique and deterministic: list maintenance happens via tool-execution hooks (Rust) — `report_extract` discovers problems/allergies → lists; `inquiry_next` collects → lists; the model never writes tables directly.
- Keys and priors: `drug_recommend` reads medication + allergy lists before DDI/contraindication checks; `inquiry_next` uses the problem list as priors; the DHSSM state vector takes problem list + PRS (§11) as static priors.
- Async evidence-integration workflow: evidence arrives (user dictation / lab report / imaging artifact) → lands as evidence rows → triggers reassessment (`dhssm_track` → `dhssm_predict` → differential update) → notify-rust desktop notification; consumption idempotent (consumed flag), audit covers every trigger. Today's F1 assumes a synchronous session — this is the Phase 1 structural补课 item (§10.1).

### 3.10 Care-plan engine (chronic-disease management loop)

**Overview**: Turns DHSSM from "risk display" into a management component — the most defensible stage for long-term "替代医生" (chronic management is protocolized); currently a Phase 3 candidate scenario (§10.2), v1 ships with M2.

**Contents**: Four care-plan elements — **target state** (e.g. BP < 130/80, individualized by age/comorbidity), **monitoring schedule** (visit cadence per chronic-disease follow-up norms), **intervention triggers** (threshold breach → escalate/adjust), **escalation rules** (when to refer); follow-up reminders and re-examination scheduling.

**Implementation**:
- Tables: `care_plan(id, patient_id, condition, status, created_at)`, `care_goal(plan_id, target_expr, rationale, guideline_ref)`, `care_trigger(plan_id, kind(monitor/escalate/refer), expr, action, cooldown)`.
- Trigger evaluation is deterministic: `dhssm_track` writes new states → trigger expressions evaluated in Rust (same pattern as §3.2 L1 thresholds) → actions generated (reminders/escalation/referral documents §10.4) — no model self-awareness.
- Goals are data: target expressions and follow-up cadence come from guidelines (versioned, auditable); individualization parameters (age/comorbidity) are data tables; goals titrate over time.
- Reminders: desktop via the existing notify-rust dep; mobile later (§10.2).
- Loop: treatment-response evaluation (§10.6) → outcome capture (§10.8 → §3.9) → goal/trigger calibration → threshold updates through the **upstream** review queue (S6; the client never promotes).

### 3.11 clinical_calc — the deterministic scoring engine

**Overview**: The convergence point for all deterministic medical arithmetic (Principle 2: medical quantitative computation is always a Rust tool — auditable, gold-standard tested, zero hallucination). The model narrates; the tool computes.

**Contents**: Calculator inventory (each = versioned rule data + gold-standard test vectors): CrCl/eGFR (Cockcroft-Gault, CKD-EPI), renal dose adjustment, DDI checks, staging & severity scores (TNM, Child-Pugh, NYHA, Wells, CHA2DS2-VASc, APACHE/SOFA, §10.5), FIB-4/fibrosis (§3.8), Lung-RADS nodule sizing (§3.7), Agatston/calcium burden, Mendelian arithmetic (`carrier_risk` is a separate tool, same pattern, §11.2), BSA and other basic conversions.

**Implementation**:
- Unified contract: `clinical_calc({calculator, params}) → {result, formula_version, inputs_echo, references[]}` — every result echoes inputs and formula version (evidence row, §3.1).
- Rules are data: formulas/thresholds/reference ranges are versioned TOML (same pattern as §3.2 `params/`), **population-aware** reference ranges (age/sex/pregnancy stratification, §9.4) — not single values. Lung-RADS / Agatston size and burden **arithmetic** belongs to `vasc_measure` (§3.7); `clinical_calc` supplies only its formulas and reference-range data, avoiding two implementations.
- Gold-standard tests: every calculator ships with published-case test vectors (e.g. the original CKD-EPI paper cases), CI-enforced — calculator changes must pass all vectors.
- Boundary: calculator selection and clinical interpretation belong to the model/physician; clinical_calc provides deterministic arithmetic and echoes inputs — wrong input produces a wrong result, but the result is always traceable.

### 3.12 Medical tool contract master table (11 tools)

All implement the existing `Tool` trait (`crates/agent`), automatically getting manifest injection, tri-state permissions (ask-to-start posture), mandatory audit, and error-feedback self-correction; grammar-constrained calls apply only where the backend supports them (Track B is the default; Track A pending validation, tech solution §6-1). Exceptions: the mandatory `red_flag_scan` path is an actor-layer pre-scan intercept (§3.6), the Tool version is only for re-checks; the PHR three lists have no model tools (§3.9).

| Tool | Input | Output | Phase |
|---|---|---|---|
| `mkg_query` | `{from, relation?, depth, limit}` | paths with evidence citations | 0 |
| `mkg_explain` | `{diagnosis \| findings[]}` | supporting/contradicting chains (with evidence_id) | 0–1 |
| `drug_recommend` | `{location/tissue, infection?, patient factors}` | `[{drug, dose, route, timing, expected tissue concentration, mechanism, risk, monitoring}]` (each cites evidence) | 0 |
| `dhssm_track` | `{patient, vars:[{name, value, unit, t?, source}]}` | write ack + trend summary | 0 |
| `dhssm_predict` | `{patient, horizon}` | `{risk_score, onset_window, driving_paths[], intervention_points[]}` | 0 (L1) / 1 (L2) |
| `clinical_calc` | `{calculator, params}` | `{result, formula_version, inputs_echo, references[]}` (§3.11) | 0 |
| `report_extract` | `{attachment, modality?}` | structured findings + MKG anatomical labels (+ 2D annotation, Stage A) | 0–1 |
| `inquiry_next` | `{state?, complaint?}` | next question/check step (pathway template × current evidence state) | 0 |
| `red_flag_scan` | `{text}` | `{hits:[{rule, severity, action}]}` (deterministic, in front of the model) | 0 |
| `carrier_risk` | `{pedigree, pattern/variant}` | `{per-pregnancy risk, inheritance pattern, explanation}` (Mendelian arithmetic, §11.2) | 1 |
| `vasc_measure` | `{measurements \| report text}` | `{stenosis %, calcium burden, diameters, Lung-RADS category}` (arithmetic only, §3.7) | 1–2 |

Contract discipline: all tools are ordinary registry entries — no medical special-casing in the agent core; `red_flag_scan` sits architecturally in front of the model (deterministic layer, never relying on model self-awareness); write-type tools (`dhssm_track`) go through PHR hooks (§3.9).

### 3.13 Evaluation framework & gold standards

**Overview**: Every phase's exit criteria are quantitative results on evaluation sets (§6/§7) — evaluation is the gate's go/no-go basis, not post-hoc decoration; without a harness, exit criteria are just slogans.

**Contents**: Evaluation-set inventory (all versioned data, signed manifests): MedQA-style subset (bounded scenarios), red-flag recall corpus (Chinese medical red flags, incl. near-miss variants), PGx rule gold-standard tests (§3.11), DHSSM held-out longitudinal validation (§3.2), 2D localization vs radiologist reads small sample (G-A), inter-rater reliability protocol (§9.1), demographic-parity (equity) evaluation, prospective validation design (Phase 2).

**Implementation**:
- `scripts/eval/` (Python, uv/lockfile pinned) + Rust integration tests (gold-standard vectors as CI fixtures).
- Evaluation sets are versioned data: every result recorded with model/KG version + sampling-parameter metadata (M2) — reproducibility = registration-dossier requirement.
- Failure-mode/adverse-event analysis (§9.1) flows through the same evaluation pipeline: incident → corpus supplementation → regression.
- Gate mapping: evaluation-set results feed directly into §5 gates and §12.4 go/no-go criteria.

---

## 4. Code architecture

```
crates/
├── agent/          # existing, untouched core (Tool trait, registry, loop, llama backend)
├── mkg/            # NEW: seed-pack install + CTE chain queries + evidence on a separate mkg.db (read-only; extraction/review upstream)
├── dhssm/          # NEW: state schema, time-series store, deterministic dynamics, θ estimation, trajectories
├── core/            # existing: config (catalog metadata), crypto, storage
├── sqlite/          # existing: + states/reports/phr_*/care_* tables (migration; MKG is not in this DB)
apps/
├── cli/
│   └── src/capabilities/
│       ├── medical/  # NEW tools: mkg_query, mkg_explain, drug_recommend,
│       │             #   dhssm_track, dhssm_predict, clinical_calc, report_extract,
│       │             #   inquiry_next, red_flag_scan, carrier_risk (Mendelian arithmetic, §11.2),
│       │             #   vasc_measure (§3.7 morphometry)
│       │             #   (all impl the existing Tool trait)
│       └── permissions.rs  # existing: medical tool policies (ask-to-start posture)
├── chat/
│   ├── ai.rs         # profile composition (mechanism retained; "medical" profile now loads the
│   │                 #   diagnostic tool set + inquiry flow instead of a persona string alone)
│   ├── medical.rs     # NEW: report assembly, signature, red-flag detection, deployment-mode gate
│   └── ui/            # report view, trajectory charts, inquiry UI
scripts/
├── build_mkg.py       # NEW (Phase 0 hand-curated seed / Phase 1 offline assembly) → signed seed pack (full pipeline: tech solution §3.1)
├── fit_dhssm.py       # NEW (Phase 1+): offline dynamics fitting → parameter TOML export
├── variant_effects.py  # NEW (Phase 1+): offline ESM/AlphaMissense scoring of variant nodes → evidence rows (§11.5)
├── register_3d.py     # NEW (Phase 2): offline ITK/Elastix pipeline
├── segment_vessels.py # NEW (Phase 2+): offline CTA vessel/organ segmentation + morphometry → artifacts (§3.7)
└── eval/               # NEW (Phase 0+): evaluation framework & gold-standard vectors (§3.13)
```

Dependency direction stays acyclic: `crates/agent ← apps/cli ← apps/chat`; `mkg`/`dhssm` are leaf crates depended on by `apps/cli` capabilities. All new code is pure Rust + SQLite → compiles on every platform (mobile gets text intake + DHSSM tracking; vision/inquiry UX scales down gracefully).

**Model routing**: one active LLM at a time (`SELECTED` static); desktop = MedGemma-2-26B (Q4 ~17GB file + KV pool; Google's official target is 80GB+ GPU, consumer Q4 viability is an open question, tech solution §6-15), mobile = E4B when viable (GGUF vs LiteRT-LM mobile paths must be decided before M3). True multi-model routing (medical→MedGemma, everyday→Qwen3) remains a post-Phase-1 evaluation.

---

## 5. Data & licensing decision gates (must resolve before each phase)

| Gate | Decision needed | Blocks |
|---|---|---|
| G1 terminology | SNOMED CT membership / UMLS license vs MeSH-only start | MKG coverage depth (Phase 1) |
| G2 drug data | DrugCentral/ChEMBL ingestion terms; national formulary sources per target market | pharmacology chain (Phase 1) |
| G3 longitudinal data | NHANES (public) sufficient for DHSSM v1? MIMIC credentialing; Framingham/UK Biobank applications | DHSSM Layer 2 (Phase 1+) |
| G4 HAI-DEF pass-through | app EULA terms text; no-weight-bundling policy confirmed | distribution (Phase 0) |
| G5 regulatory path | NMPA Class III / FDA strategy per target market; which scenarios launch as "investigational/research" vs approved | deployment mode (Phase 2→3) |
| G6 anatomical 3D data | open model licenses (Visible Human derivatives etc.) | registration Stage B (Phase 2) |
| G7 genomic data | 人遗条例 (HGR regulation) compliance for human genetic resource information; gnomAD/ClinVar/OMIM/PharmGKB license terms; domestic population-frequency sources | genomic track (Phase 1+) |
| G8 vascular data & claims | public coronary/aortic CTA + MICCAI challenge-data licenses; NMPA Class III / FDA pathway for automated stenosis quantification (FFR-CT class) | vascular V-B/V-C (§3.7) |

---

## 6. Implementation path

### Phase 0 — Diagnostic agent v1 on ChatX (weeks; no clinical claims)
**Build**: MKG-lite (**hand-curated respiratory seed** — MeSH descriptors + manually entered drug entries only, no bulk DrugCentral/WHO import; installed as a signed seed pack into a separate `mkg.db`, full pipeline: tech solution §3.1), **PHR three lists (problem / medication / allergy — §10.1) as first-class SQLite structures** (Rust-internal hooks, not model tools), DHSSM Layer 1 (deterministic rules + thresholds + trend tracking on user-entered vitals), tools (`mkg_query`, `drug_recommend` (Phase 0: hand-curated subset only, no tissue-concentration prediction), `dhssm_track`, `clinical_calc`, `red_flag_scan`, `report_extract`), structured inquiry flow (incl. family/genetic history), signed report v1, audit.
**Gate**: G4 + G2-lite (per-item license review of the hand-curated drug subset; bulk DrugCentral ingestion waits for G2, Phase 1).
**Product boundary (首诊禁止)**: the consumer tier offers health education, monitoring, and follow-up support; autonomous diagnostic claims for first-visit patients are not a legally available consumer feature in China (§10.7) — diagnostic authority lands in the physician edition (Phase 2→3). Copy and UI must reflect this tier split structurally.
**Exit criteria**: end-to-end loop runs on-device for a bounded scenario set (e.g. respiratory symptoms + vitals): intake → MKG-grounded differential with evidence chains → DHSSM risk trajectory → signed report → audit trail. Eval: MedQA-style subset + red-flag recall corpus.
**Why first**: every piece rides existing ChatX machinery (tools, audit, signing, SQLite, voice, vision); the new work is knowledge infrastructure, which is the real bottleneck anyway.

### Phase 1 — State & evidence deepening (months)
**Build**: DHSSM Layer 2 (offline fitting on NHANES/open data → parameter export), care-plan engine v1 (targets + follow-up schedules + intervention triggers → reminders, §10.2), outcome-feedback capture (§10.8), genomic track Phase 1 (PGx checks, pedigree family-history intake, carrier-risk calculator — §11), MKG extraction pipeline (MedGemma-assisted literature relations → human review queue = S6 loop), 2D lesion localization (Stage A §3.4), voice medical dictation (E4B audio spike), quantization tier decision (Q4 vs Q6/Q8 eval), mobile E4B catalog entry.
**Gates**: G1–G4 resolved; G7 before variant/PGx edges ship.
**Exit criteria**: DHSSM predicts onset windows on held-out longitudinal data with clinician-rated plausibility; MKG grows ≥1 verified edge/review-week; 2D localization report validated against radiologist reads on a small sample.

### Phase 2 — 3D, registration, clinical validation (year-scale; partnership-gated; deep dive §12)
**Build**: offline registration pipeline (Stage B), offline vascular segmentation/reconstruction pipeline (V-B, §3.7), pharmacology PK/PD tissue-concentration prediction, hospital collaboration → prospective validation, regulatory submission preparation (G5), trajectory visualization mini-programs (X runtime).
**Exit criteria**: clinician blind-test agreement measured; validation report complete; regulatory pathway chosen.

### Phase 3 — Autonomous deployment in approved scenarios
**Build**: deployment-mode gate enforcement (autonomous vs review-required per scenario/jurisdiction), approved scenarios launch (the conversations' candidates: primary-care screening, chronic-disease management, home inquiry, palliative care — each with its own validated scope), continuous KB update cadence, fleet model updates from upstream releases.
**This is where "替代医生" becomes a legal reality rather than a design goal** — in approved scenarios, with the audit/signature infrastructure already proven in Phases 0–2.

---

## 7. Roadmap summary

| Milestone | Contents | Gate | Size |
|---|---|---|---|
| **M0 ✓** | MedGemma-2-26B in desktop catalog | — | done |
| **M1 = Phase 0** | MKG-lite (hand-curated seed pack) + PHR three lists + DHSSM L1 + medical tools + inquiry + signed reports + red flags + 首诊禁止 tier boundary | G4 + G2-lite | weeks |
| **M2 = Phase 1a** | DHSSM L2 fitting + care-plan v1 + MKG extraction pipeline + PGx/pedigree/carrier risk (§11) + eval harness | G1–G3, G7 | months |
| **M3 = Phase 1b** | 2D localization + dictation + quantization tiers + mobile E4B | G3 | months |
| **M4 = Phase 2** | 3D registration + vascular V-B + PK/PD + clinical validation | G5, G6, G8 | year-scale |
| **M5 = Phase 3** | autonomous deployment in approved scenarios | G5 | regulatory-gated |

---

## 8. Risks & open questions

1. **"Replacement" is a regulatory status, not a feature** — the architecture makes autonomous operation possible and attributable from Phase 0; legal operation as diagnoser waits on G5. Product copy must not promise diagnostic authority ahead of the gate.
2. **Quantization vs medical accuracy** — Q4 hurts medical tokens more (community finding; DB conversation flagged a 1.5 q4_0 overfit issue) → M3 eval decides the catalog default tier.
3. **Registration difficulty is real** — staged honestly (§3.4); in-app 3D registration only after offline pipeline proves value.
4. **Data licensing** — G1–G3, G6 are hard gates; MeSH-only start keeps Phase 0 unblocked, terminology depth waits on decisions.
5. **DHSSM validity** — deterministic Layer 1 is auditable but crude; Layer 2 fitting needs real longitudinal data (G3) and clinician-rated plausibility checks before any risk numbers are shown to users as predictions rather than indicators.
6. **E4B audio (GEMMA4A) on Metal/Vulkan** — unverified; spike in Phase 1.
7. **KV budget for 128K context** — `kv_budget_mb=2048` is small for long EHR/state histories; per-model medical budget guidance (settings hint).
8. **HAI-DEF pass-through** — no weight bundling + EULA terms is the Phase 0 baseline; derivative-model distribution would trigger HAI-DEF Terms §3.1 obligations (no fine-tuning planned).
9. **Sampling parameters** — temp=0.8 hard-coded; medical reasoning benefits from lower temp → per-model metadata (M2).
10. **@bot path is tool-free by design** — family-group medical Q&A gets a **read-only tool subset** wired into `Cmd::Ask` in M2 (`mkg_query`, `clinical_calc` + actor-layer red-flag pre-scan), not write tools or `drug_recommend`.
11. **Vascular/organ quantification claims are device software** — automated stenosis %, FFR-CT-class, and nodule-CAD claims trigger NMPA Class III (and FDA pathway abroad); V-A/V-B stay at "measurement, requires review" until G8 resolves (§3.7).

---

## 9. Gap analysis — what is still missing

The design above covers the capability → architecture → path spine; the areas below are **not yet designed**. Each notes the phase where it becomes a blocker.

### 9.1 Clinical governance (blocks Phase 1 exit criteria)
- **Clinical review structure**: MKG edges, DHSSM thresholds, red-flag corpora, and the antibiotic tables all need clinician validation. No advisory structure exists → need clinical advisors or a hospital informatics partnership before the "clinician-rated plausibility" exit criterion can be met.
- **Evaluation protocol**: beyond "MedQA-style subset + red-flag recall": golden reference sets per scenario, inter-rater reliability protocol, failure-mode/adverse-event analysis, demographic-parity (equity) evaluation, prospective validation design (Phase 2). Evaluation framework design: §3.13.
- **Special populations**: pediatric / obstetric / geriatric / renal-hepatic impairment dose safety is undesigned; dosing errors are fatal there. Per-population validation gates before those scenarios go live.
- **Incident response**: no plan for a medical-error incident (report → clinical review → KB/parameter fix → notify affected users).
- **Antimicrobial stewardship**: `drug_recommend` must encode stewardship rules (spectrum escalation, culture-driven de-escalation), not just a convenience table.

### 9.2 Regulatory depth (extends G5)
- **EU AI Act**: diagnostic AI = high-risk system → conformity assessment, technical documentation, human oversight, logging requirements. Missing from the gates.
- **China**: PIPL treats medical/health data as sensitive personal information (separate consent, strict rules); 人类遗传资源管理条例 if genomic data enters scope; NMPA Class III registration requires human clinical trials → years, shapes Phase 2→3.
- **Informed consent & liability**: patient consent flows; malpractice liability allocation (deployer vs. manufacturer vs. user) per jurisdiction.
- **Post-market surveillance**: performance monitoring and update-reporting obligations after approval.
- **Output licensing**: HAI-DEF terms govern model outputs — signed reports distributed to hospitals need legal review against those terms.

### 9.3 Health-data protection at rest (blocks Phase 0)
- **Encryption at rest**: ChatX's SQLite is currently plaintext on disk (verified: message `text_content` readable via sqlite3). Patient states/reports need at-rest encryption — extend the sealed-keystore pattern (per-profile data key).
- **Multi-patient isolation & access control**: family use implies several health records on one device; who may view whom needs an explicit policy model (guardianship for elders, minors' records).
- **Data lifecycle**: right to erasure/export; de-identification before literature-extraction ingestion; health-record backup/recovery — currently device-local only; E2E cross-device sync design missing.
- **Signature key management**: reports sign with device identity keys — lost device, rotation, revocation scenarios undesigned.
- **Extraction-pipeline poisoning**: ingested literature is adversarial text → prompt-injection / knowledge-poisoning surface; the human review queue exists but must be an explicit security boundary with quarantine.

### 9.4 Clinical data standards
- **DICOM ingestion**: real imaging is DICOM (metadata, windowing, DICOM SR) — the current design assumes photo attachments; Stages A/B need a DICOM path (pure-Rust parser or offline conversion). The vascular track (§3.7 V-B) makes this a hard dependency, not a nice-to-have.
- **FHIR depth**: the physician edition needs resource-level modeling (Observation / Condition / MedicationRequest) and terminology binding (depends on G1).
- **Chinese medical content**: MKG seeds are Western-centric (MeSH/WHO/DrugCentral); Chinese guidelines (中华医学会), terminology, and formulary sources are missing — the target market is likely China; TCM if in scope.
- **Ontology governance**: schema ownership, versioning, and a contradiction policy when sources disagree (evidence weights exist; contradiction resolution does not).
- **Population-dependent reference ranges**: lab ranges vary by age/sex/pregnancy — `report_extract` threshold tables must be population-aware, not single-valued.

### 9.5 Product & UX
- **User journeys per persona** (patient / family / clinician) undescribed; vitals data-entry burden is the real adoption barrier → device integration design needed (HealthKit / Health Connect / BLE BP cuffs & oximeters; currently "wearables (later)" with no specifics).
- **Uncertainty presentation**: how confidence / requires-review markers appear to lay users; automation bias in both directions (over-trust and under-trust).
- **Offline capability matrix** and degraded experience on weak hardware (26B won't fit phones; E4B capability degradation undesigned).
- **Escalation to humans**: triage hand-off to a real clinician (telemedicine) undesigned; longitudinal care loop (medication adherence, follow-up reminders) missing.

### 9.6 Technical & operational
- **Latency budget**: interactive inquiry on 26B MoE consumer hardware — tokens/s target and streaming UX expectations (existing machinery helps; measure in Phase 0).
- **Test strategy**: golden tests for medical calculations (CrCl / dosing), MKG query regression, red-teaming of refusal boundaries, quantization-sensitivity harness (M3 mentions the eval but no method).
- **KB & model update distribution**: signed delta updates via the data-pack download channel (model/knowledge packs, not x-m); model-version migration (MKG/DHSSM parameters may depend on model capability).
- **Production monitoring / drift**: for later fleet deployment — design hooks now (audit log exists; add outcome-feedback capture).

### 9.7 Organization & scope discipline
- Clinical advisory capacity acquisition; hospital-partnership strategy for Phase 2 validation.
- Data-licensing budget (SNOMED CT membership, UK Biobank fees; MIMIC credentialing is free but requires training).
- **Scope discipline**: solo developer vs. six-system scope — define the minimum clinically meaningful product: **one disease pathway end-to-end** (e.g. respiratory symptoms + vitals → DHSSM trajectory → signed report) beats horizontal coverage.

---

## 10. Medical-process gaps (end-to-end view)

**Structural finding**: the current design is an **episodic pipeline** (symptom → inquiry → differential → report), but the medical process is a **longitudinal management loop** (prevention → monitoring → encounter → treatment → follow-up → adjustment). Stages 4–7 (encounter → diagnosis → treatment) are the best-covered; everything before and after is thin or absent.

| Process stage | Coverage today | Gap |
|---|---|---|
| Prevention & screening | ✗ (design starts at symptoms) | screening programs by risk group, vaccination reminders, health-checkup interpretation as an entry point |
| Health monitoring | 🟡 DHSSM stores time series | care-plan/scheduling layer designed (§3.10) |
| Triage & intake | 🟡 inquiry flow | medical-record completeness standard, graded triage levels, referral documents |
| Diagnostics | ✗ | next-best-examination engine, staging/severity scoring |
| Diagnosis | ✅ differential + evidence chains | diagnostic criteria as first-class versioned data, adversarial differential, "cannot diagnose yet" path |
| Treatment | 🟡 pharmacology chain | non-pharmacologic therapy, surgical referral, pregnancy/geriatric categories, MDT mode, response-evaluation loop |
| Execution & monitoring | ✗ | medication adherence, adverse-reaction capture |
| Follow-up / chronic care | 🟡 component design added (§3.10) | v1 ships with M2; full loop is a Phase 3 candidate scenario |
| Referral | 🟡 red-flag → emergency | graded triage, upward/downward referral, referral letters |
| Emergency | 🟡 detection exists | response workflow (call, location share, bystander guidance) |
| Palliative / end-of-life | ✗ | acknowledged stage; out of scope for now |
| Public health | ✗ | family-cohort signals — privacy design decision required |

### 10.1 Longitudinal backbone: the personal health record
- The medical process is keyed by three lists, now designed as first-class SQLite structures (component design: §3.9): **problem list, medication list (current + past), allergy list**. Everything downstream keys off them: DDI checks need the medication list, contraindication checks need allergies + problems, DHSSM risk needs the problem list as priors.
- An episode-independent **PHR** (personal health record) spanning encounters: problems, medications, allergies, lab/imaging history, encounter summaries. DHSSM states are one component of it, not the whole record.
- **Asynchronous evidence integration**: real care arrives out-of-band (symptoms today, labs in 3 days, imaging next week). Needed: "new evidence arrived → reassess → notify user" workflow; today's flow assumes a synchronous session — workflow design: §3.9.

### 10.2 Care-plan engine (chronic-disease management loop)
- The piece that turns DHSSM from "risk display" into management: a **care plan** = target state (e.g. BP < 130/80, individualized by age/comorbidity) + monitoring schedule (visit cadence per 慢病随访规范) + intervention triggers (threshold breach → escalate/adjust) + escalation rules (when to refer).
- Follow-up reminders and re-examination scheduling (desktop notifications via the existing `notify-rust` dep; mobile later); goal titration over time.
- This is the stage where "替代医生" is most defensible long-term (chronic management is protocolized); component design: §3.10 — currently only a Phase 3 candidate scenario, v1 ships with M2.

### 10.3 Prevention & screening entry points
- The design starts when the patient is already sick. Missing: **screening programs by risk group** (lung cancer LDCT for smokers per guidelines, cervical/colorectal screening schedules), vaccination reminders, health-checkup report interpretation as a common entry point (A3 already covers report reading — wire it to risk stratification, not just explanation).
- DHSSM is actually well-suited for asymptomatic risk trajectories; the prevention entry is where it earns its keep before any symptom appears.

### 10.4 Triage, referral & emergency response workflow
- **Graded triage**: red-flag → emergency detection exists, but the process needs graded levels (e.g. 急诊四级分诊 style: immediate / urgent / routine / self-care-with-observation) driving different workflows — including "self-care with defined re-evaluation window" (the most common real outcome, currently undesigned).
- **Referral documents**: when the system decides the case exceeds its scope, it should generate a referral letter (转诊单: summary of findings, evidence chains, questions for the receiving clinician) — the honest "I cannot handle this" artifact, and the bridge to real care. Upward/downward referral (双向转诊) for the physician edition.
- **Emergency response beyond detection**: tel: dialing emergency services, location sharing (geo import exists in the X SDK), bystander first-aid guidance (CPR cadence via the voice loop/TTS while waiting for the ambulance). Detection without a response workflow is a dead end.
- **Design landing**: triage levels are versioned data (immediate/urgent/routine/self-care-with-observation-window) driving different workflows; referral letters = report-object variants (findings summary + evidence chains + questions for the receiving clinician), generated by `apps/chat/medical.rs`; bidirectional referral status tracked in the PHR (§3.9).

### 10.5 Diagnostics: criteria, staging, examination selection
- **Diagnostic criteria as first-class MKG data**: versioned criterion sets (e.g. diabetes diagnostic criteria, classification criteria for autoimmune disease) — the differential engine should evaluate cases against criteria, not just symptom associations, and cite which criteria are met/unmet.
- **Staging & severity scoring**: TNM, Child-Pugh, NYHA, Wells, CHA2DS2-VASc, APACHE/SOFA — deterministic calculators belonging in `clinical_calc`; staging drives treatment thresholds, so its absence breaks the treatment chain for oncology/cardiology cases.
- **Next-best-examination engine**: examination indication + yield + cost + radiation/contrast risk → "what to check next and why" (the examination nodes exist in the MKG type list; the selection workflow does not).

### 10.6 Treatment completeness
- **Non-pharmacologic therapy plans**: lifestyle prescription (diet/exercise/sleep), physiotherapy, psychological intervention — currently only implicit in DHSSM `intervention_points`.
- **Surgical/procedural referral thresholds**: when findings cross an intervention threshold, the workflow must say so explicitly (and generate the referral artifact, §10.4).
- **Population categories missing from the pharmacology chain**: pregnancy/lactation risk, geriatric potentially-inappropriate medications (Beers criteria), the existing renal/hepatic adjustment is only part of dosing safety.
- **MDT mode for complex cases**: multi-specialty chains queried in parallel and reconciled (or handed to human multi-disciplinary review) — the single-pathway design breaks down for multimorbidity.
- **Treatment-response evaluation loop**: plan → scheduled re-evaluation (symptoms + repeat labs via §10.1 async integration) → titration/switch. Without it, the system gives one-shot advice and loses the longitudinal relationship that makes it useful.

### 10.7 Process-level regulatory constraints (China context)
- **首诊禁止**: 《互联网诊疗管理办法》 prohibits online diagnosis for first-visit patients; online 诊疗 is limited to follow-ups (复诊) of common chronic/some rare diseases with real physician involvement. This **shapes the consumer product boundary**: the app can do health education, reference, monitoring, and follow-up support — but "autonomous diagnosis for first visits" is not a legally available consumer feature in China. The phased path (§6) must reflect this: consumer tier = education/monitoring/follow-up; diagnostic authority = physician-edition deployments inside licensed institutions.
- **Prescription boundary**: OTC advice vs. prescription-drug information vs. actual prescribing (requires a licensed physician + pharmacist review 处方审核). The pharmacology chain output must carry this boundary structurally (recommendation classes), not as a disclaimer footer.
- **Cost/insurance awareness**: 医保目录 coverage affects real drug choices; recommendation engines that ignore cost are ignored in practice. At minimum, flag formulary status when the data is available.
- **Infectious disease reporting**: mandatory reporting obligations (传染病上报) if the system ever aggregates cases — interacts with the family-cohort signal question (§10.8).

### 10.8 Outcome feedback & the accuracy loop
- S6 currently learns from **literature only**. The medical process produces its own ground truth: final/delayed diagnoses after real encounters, treatment outcomes, user-reported resolution. Needed: outcome-capture hooks (did the user get better? what did the hospital finally diagnose?) feeding DHSSM calibration and MKG edge weights.
- Without this loop the system cannot self-measure; with it, accuracy claims become evidence-based (and regulatorily required eventually).
- **Design landing**: outcome-capture hooks = structured follow-up (user-reported resolution? hospital final diagnosis?) → `outcomes` table → feeds DHSSM calibration (§3.2 L2 refit) and MKG edge weights (§3.1); family-cohort signals default off in the consumer tier (privacy decision, above).
- **Family-cohort signals** (household illness clustering → influenza-like outbreak detection) are a unique ChatX capability (the family group is a natural cohort) but privacy-sensitive: an explicit design decision is required (probably: off in the consumer tier; the data would never leave devices anyway under the sovereignty model, but aggregate reporting would).

### 10.9 Care roles & caregiver workflow
- Real elderly care involves **care recipients and caregivers as distinct roles**: medication reminders must reach the right person, guardianship access (§9.3) must be role-based, and the caregiver needs their own education/reminders. The design assumes a single user-per-device; the family scenarios (A8) imply multi-role state.
- **Design landing**: role model (care recipient/caregiver/guardian) as first-class state; reminders routed by role; the guardianship access matrix (§9.3) determined by role, not device — multi-role state is a Phase 2 structural item.

---

## 11. Genetic & genomic layer — where genetic diseases are handled

Genetic information is not one process stage; it is a **vertical layer cutting across the whole flow**: it shapes prevention (carrier screening), diagnosis (variant interpretation), treatment (PGx dosing), and family risk (inheritance/cascade). Design principle: **the app surfaces curated genetic knowledge and computes deterministic risk arithmetic — it never performs primary variant interpretation** (that is clinical-grade work requiring accredited labs; in China, human genetic resource information is further governed by 人类遗传资源管理条例 + PIPL sensitive-person-information rules).

### 11.1 Genetic disease classes → handling component

| Class | Examples | Handling | Phase |
|---|---|---|---|
| Monogenic / Mendelian | thalassemia, Huntington's, cystic fibrosis | MKG variant→gene→disease edges; deterministic carrier/recurrence-risk engine; pedigree intake (§11.2) | 1 |
| Polygenic / multifactorial | T2D, hypertension | PRS as static priors in the DHSSM state vector | 2 |
| Pharmacogenomics (PGx) | CYP2C19×clopidogrel, HLA-B*5701×abacavir, G6PD×primaquine | genotype-aware checks in `drug_recommend` (§3.3) | 1 |
| Chromosomal | trisomy 21, microdeletions | report interpretation only — physician edition | 3 |
| Somatic / tumor | EGFR mutation → TKI; BRCA → PARP inhibitor | physician edition, clinical-grade pipeline | 3 |
| Reproductive / carrier screening | couple screening, cascade testing | family-group flow (§11.3) | 2 |

### 11.2 Components

- **Variant store in MKG**: `gene` nodes (existing §3.1) + `variant` nodes carrying ClinVar classification (P/LP/VUS/B/L) + population allele frequencies (gnomAD); inheritance-pattern edges (AD/AR/X-linked/mitochondrial) from gene → disease. Sources: ClinVar (open), gnomAD (open), OMIM (licensed → G7), PharmGKB (PGx).
- **PGx checks**: deterministic genotype→drug rules computed in Rust (same auditable pattern as the DDI matrix): known PGx contraindications/dose adjustments are facts, MedGemma narrates them; unknown genotype → "PGx testing may be considered" note when guideline-supported.
- **Carrier / recurrence-risk engine**: Mendelian arithmetic (AR carrier×carrier → 25% per pregnancy; AD → 50%; X-linked sex-dependent patterns) — deterministic, zero hallucination; genetic priors feed DHSSM "why-disease" explanations (§3.2).
- **Pedigree intake**: three-generation family history as structured inquiry data (§3.6) — the input the risk engine and inheritance edges consume.
- **PRS priors** (Phase 2): polygenic risk scores enter the state vector as static offsets shifting trajectory thresholds; requires cohort calibration (G3). Known equity issue: GWAS are Eurocentric → population-specific calibration needed for Chinese users; disclose the limitation in reports.

### 11.3 Family cascade — ChatX's unique channel

- The E2E family group is a natural **cascade-screening channel**: one member diagnosed with a hereditary condition → relatives opt into their own risk assessment; results stay inside the family's E2E channel, never aggregated server-side. Cloud medical AI cannot easily replicate this (no cohort graph, PHI sovereignty).
- Guardianship access (§9.3, §10.9) governs minors'/elders' genetic records.
- 人遗条例 + PIPL compliance reinforces the local-first architecture: raw genetic data never leaves devices; only curated reference data (ClinVar/gnomAD subsets) is seeded or downloaded; cross-border provision restrictions make on-device processing the compliant default.

### 11.4 Boundaries

- **No primary variant calling/interpretation in-app** — surface curated classifications with citations; novel-variant interpretation belongs to accredited labs / genetic counselors.
- Genetic-diagnosis claims follow the tier boundary (§10.7): consumer tier = education, risk awareness, referral to 遗传咨询; diagnostic authority = physician edition.
- Reproductive/genetic counseling referral is a hard stop, not a suggestion.

### 11.5 Protein & variant-effect prediction — the offline evidence pipeline

Protein AI (AlphaFold DB 200M+ structures, 2024 chemistry Nobel; ESM/ESM3; RFdiffusion/ProteinMPNN) is a **computational-biology toolchain, not an app-runtime component**. Its application surface, and this project's relationship to each:

| Protein-AI area | Representative work | Role here |
|---|---|---|
| Structure prediction | AlphaFold 2/3/4, ESMFold | Offline reference data (physician-edition pharmacology); not in-app |
| Drug discovery (binding/ADMET/off-target) | Isomorphic Labs, PocketGen | Out of consumer scope; informs §3.3 only via curated references |
| De novo protein design | RFdiffusion, ProteinMPNN, ESM3 (esmGFP) | Out of scope (therapeutic R&D) |
| **Variant-effect prediction** | **ESM variant effects, AlphaMissense** | **In scope (Phase 1+): pathogenicity evidence on `variant` nodes** |
| Engineering / industrial enzymes | ProGen, stability predictors | Out of scope |
| Agriculture / basic research | plant pLM frameworks | Out of scope |

**Integration design**:
- `scripts/variant_effects.py` (offline, GPU): batch-score MKG `variant` nodes with ESM/AlphaMissense representations → stored as `evidence` rows (source, score, citation) attached to the node. The app **cites** these scores; it never computes them on-device (same offline-pipeline pattern as `fit_dhssm.py` / `build_mkg.py`).
- VUS workflow: variant-effect scores are **one evidence channel** alongside ClinVar classification, gnomAD frequencies, and literature extraction — the human review queue (§3.1) adjudicates; no automatic P/LP reclassification.
- This reinforces §11.4: the app stays a curator/surfacer of genetic evidence, not an interpreter.

---

## 12. Phase 2 deep dive — 3D registration, vascular quantification, PK/PD, clinical validation

### 12.1 Why year-scale: the critical path is institutional, not technical

Phase 2 bundles three workstreams whose bottlenecks are all **people and institutions, not code**:

| Workstream | Real bottleneck | Realistic duration |
|---|---|---|
| 3D registration | Ground truth needs expert annotation; training/validation data needs hospital PACS access | Method iteration on public data: months (parallelizable); real-cohort access: 6–12 months |
| Vascular segmentation (V-B, §3.7) | Labeled CTA data scarce; cardiac motion degrades non-gated acquisitions; automated stenosis claims = Class III device software | Method on public data: months; clinical claims: regulatory pathway (years) |
| PK/PD | Tissue-concentration data is scarce; individualized validation needs treated patients with follow-up | Model building: months; outcome-validated dosing: only via the §10.2 care loop (years) |
| Clinical validation | 伦理审查, consent, recruitment, prospective collection, (optionally) NMPA Class III | Retrospective multi-center: 6–12 months; prospective: 12–24 months; registration route: 2–4 years |

The sequential chain — method needs data → data needs ethics/partnership → validation needs method+data → registration needs validation — is what produces "year-scale". Code is the *fastest* link in that chain; institutions are the *slowest*. **Design consequence: front-load institutional work, and make technical work parallelizable and early-falsifiable.**

### 12.2 Difficulties, per component

**3D registration (§3.4):**
1. **Modality gap** — CT/MRI/PET have fundamentally different intensity semantics; cross-modal alignment is harder than same-modal.
2. **Deformable, dynamic anatomy** — respiration moves the diaphragm centimeters; cardiac motion, bowel gas, position changes defeat static registration; 4D acquisition or motion models are required for true accuracy.
3. **Inter-patient variation** — atlas-based alignment fails on outliers; deformation/learning-based registration needs training data that only partners can provide.
4. **No ground truth** — "correct registration" has no gold standard; validation is proxy: landmark-based target registration error (TRE, mm) and clinician adjudication.
5. **Error propagation** — registration error → localization error → staging/treatment error; the chain is unforgiving.
6. **Compute** — full 3D deformation fields on 512³ volumes; hence the offline-pipeline placement (§3.4 Stage B), never in-app first.

**PK/PD:**
1. **Tissue-data scarcity** — published PK is overwhelmingly plasma; lung/tissue penetration is sparse, invasive, or animal-derived.
2. **Covariate complexity** — PGx polymorphisms (§11), renal/hepatic function, age/weight, DDIs, disease states must be measured *in cohort* for population PK; population differences matter (e.g. CYP2C19 poor-metabolizer frequency differs markedly between East and West Asian populations → Western popPK priors must be rebased for Chinese cohorts).
3. **Identifiability** — multiple ODE parameterizations fit the same plasma curves; structural misspecification only surfaces when extrapolating to tissue/dose.
4. **Validation needs outcomes** — efficacy/toxicity after dosing exists only in treated patients → the care-plan loop (§10.2) + outcome capture (§10.8) *are* the validation instrument; start collecting from the first user.
5. **Licensing** — comprehensive interaction/tissue databases are expensive; open sources have gaps.

**Clinical validation:**
1. **Procedural time** — ethics review, consent flows, data-use agreements; in China medical data is PIPL sensitive personal information with strict handling (plus cross-border assessment if applicable).
2. **Statistical power** — agreement/non-inferiority endpoints on diagnostic claims need power calculations; rare conditions → small n → wide CIs.
3. **Spectrum bias** — validation cohorts differ from deployment populations (severity, comorbidity, scanner mix); performance does not transfer silently.
4. **Imperfect reference standards** — biopsy is invasive; "final diagnosis" evolves with follow-up.
5. **Clinician ceiling** — blinded reader studies are bounded by human inter-rater variability; that variability, not 100%, is the achievable target.
6. **Liability** — adverse-event attribution with AI involvement is legally undefined; signed reports (§3.5) + deployment-mode gates are the engineering answer, but the framework is jurisdiction-dependent.

### 12.3 Design: compress and de-risk

1. **Front-load institutions** — start ethics/partnership conversations *before* being technically ready; expedited ethics for de-identified retrospective data is the fastest legitimate path to real cohorts.
2. **Public data first** — build and falsify methods on public DICOM collections (no ethics gate); arrive at hospitals with a working system → trust → faster partnership.
3. **Pre-register protocols** — forces endpoint clarity now, speeds regulatory review later, prevents outcome-switching.
4. **Stage-gates with kill criteria (§12.4)** — year-scale time is only ever spent on a stage that *passed* the previous gate, never on hope.
5. **Offline-heavy architecture** — registration and popPK fitting are offline Python pipelines; the app consumes artifacts (same pattern as DHSSM Layer 2 parameter files and §11.5 variant effects). Keeps the app surface small and avoids on-device regulatory questions.
6. **Blinded reader studies as the value proof** — clinicians randomized AI-assisted vs unassisted; measure the delta in sensitivity/specificity/time-to-call. This design is respected by both journals and regulators.
7. **Evidence dossier from day one** — every validation result, failure analysis, and model version enters a structured dossier; assembling a registration package later is orders of magnitude faster if the dossier already exists.
8. **Product-as-data flywheel** — care-plan (§10.2) + outcome capture (§10.8) + PGx (§11) generate the longitudinal/covariate data that PK validation needs; with consent, the deployed system becomes its own evidence source (slow by design — start collecting from the first user).
9. **Parallelize the critical path** — methods (public data) ∥ institutional work (ethics/partnerships) ∥ regulatory pre-consultation (器审中心 前置沟通; 创新医疗器械特别审批 channel if core technology is patentable).
10. **IST fast lane** — investigator-initiated studies through hospital partners generate prospective data faster than company-sponsored trials; publishability motivates clinician participation.

### 12.4 Stage-gates (go/no-go criteria — numbers fixed with clinicians, not by developers)

| Gate | Criterion (illustrative) | If failed |
|---|---|---|
| G-A: 2D localization (Stage A) | lesion-level agreement with radiologist reads ≥ inter-rater baseline, on public + partner retrospective sets | revisit annotation protocol/model before any 3D investment |
| G-B: registration TRE | target registration error distribution within clinically acceptable mm on prospective-cohort landmarks | fall back to 2D-only claims; do not ship 3D localization |
| G-C: PK/PD plausibility | popPK predictions match observed concentrations within a pre-set fold on held-out patients | rebase covariates; restrict to plasma-level guidance |
| G-D: validation endpoint | pre-registered primary endpoint met in blinded reader study | scope-reduce to monitoring/wellness tier (§10.7) |
| G-E: regulatory readiness | dossier complete; classification confirmed via pre-consultation | re-plan market/timeline |
