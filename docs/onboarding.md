# FFLOCore — Engineering Onboarding

> **Audience:** a new engineer joining the FFLOCore project.
> **Purpose:** give you the mental model — what this is, why it exists, how it's built, where we are, and where to look next.
> **Language note:** FFLOCore's design docs were historically written in Chinese. This file is the **English entry point**; deeper docs (PRD, architecture, ADRs) are linked at the end and may still be in Chinese.

---

## 1. What FFLOCore is — in one paragraph

FFLOCore is an **enterprise-grade, privately-deployed LLM gateway and governance hub**, written in Rust. It is the bottom layer of the FFLO three-layer architecture:

```
百艺 Artes      (application layer — job-specific skill packs)
工肆 FFLOWork     (workstation layer — enterprise agent runtime)
FFLOCore    (hub layer — THIS PROJECT: model routing + governance)   ← you are here
```

FFLOCore owns the **"top model" corner** of the Agent golden triangle: it takes 40+ frontier and Chinese LLMs and serves them to the upper layers in a **unified, reliable, governable, auditable** way. It is **invisible to employees** (they call models through FFLOWork and never see the gateway) and **visible only to admins/owners** (embedded in FFLOWork's Admin mode).

Vision tagline (translated): *"FFLOCore — fuse the many models into one hall. Compute, usage, data, and security all converge here; the foundation and guardian of enterprise AI."*

---

## 2. Why it exists — the four pain points it solves

Enterprises adopting AI hit four problems. FFLOCore was built to solve exactly these:

1. **Model fragmentation** — Claude / GPT / Gemini / DeepSeek / Qwen / GLM / Kimi / Doubao… dozens of models, four incompatible protocols (OpenAI Chat / Responses / Anthropic Messages / Gemini), each unreliable alone (rate limits, 5xx, regional outages).
2. **Uncontrollable, unattributable cost** — no per-account / department / project / model attribution; no tiered budgets; no overspend alerts.
3. **Security & compliance gaps** — upstream keys in plaintext, no tenant isolation, no PII redaction, no actor-level audit trail.
4. **Private delivery blocked** — the previous Go path (a fork of `new-api`) was stuck on AGPL-3.0 licensing and could not be legally delivered as a closed-source, customized gateway.

**Decision (already made):** a **Rust hybrid architecture** =
- **Embed** the TensorZero reliability kernel (Apache-2.0 — legally closed-source-distributable) for the hardest, most error-prone part (ordered fallback + backoff + jitter + streaming fallback + dynamic credential injection).
- **Self-build** the five governance layers on top.
- **Clean-room reference** `new-api` (AGPL) for protocol-conversion *patterns only* — never linked or copied into the binary.

---

## 3. Scope — what's in and what's deliberately out

**In scope:**
- Multi-model routing (40+ overseas + Chinese providers).
- Four-protocol conversion (Chat / Responses / Anthropic / Gemini) through a **neutral Intermediate Representation (IR)** hub.
- Reliability fallback (reused from TensorZero).
- **Internal** cost attribution (account / app / model / provider) + tiered budgets (org → team → project → individual) + soft/hard overspend alerts + RPM/TPM rate limiting.
- Multi-tenant RBAC + row-level isolation; upstream keys in KMS/Vault.
- Actor-level append-only audit; tiered content/thinking retention; GDPR cascade delete.
- Guardrails / PII redaction (pre-redact + post-moderate).
- Semantic cost-saving routing (simple tasks → cheap models).

**Out of scope (explicitly NOT built):**
- ❌ External billing / invoicing / subscriptions / reselling. (Cost line is narrowed to *internal* attribution + budgets + alerts; "eventually consistent" is acceptable — no hard oversell prevention.)
- ❌ Employee-facing workstation / agent runtime / skill packs — that's **FFLOWork / Artes**, not here.
- ❌ External multi-customer SaaS billing platform. FFLOCore is **internal, private-deployment** only.

---

## 4. Architecture — the mental model

FFLOCore is a **seven-layer** gateway with a strict **data-plane / control-plane** split:

| Layer | Name | Responsibility |
|-------|------|----------------|
| **L0** | Edge / ingress | The four protocol entry points (axum/tower); auth; the assembly point |
| **L1** | Protocol conversion (IR) | Neutral IR hub-and-spoke (`provider ↔ IR ↔ provider`, O(M+N)) |
| **L2** | Guardrails / PII | Pluggable pre-redact + post-moderate chain |
| **L3** | Routing & semantic cost-saving | Conditional + semantic routing; shadow → live |
| **L4** | Reliability kernel | **Embedded TensorZero** (fallback, cooldown, retries) |
| **L5** | Metering / billing / governance | Tenancy, budgets, rate limit, cost ledger, secrets |
| **L6** | Audit / retention / observability | Append-only audit, tiered retention, OTLP/Prometheus |

Two architectural anchors a newcomer should internalize:
- **The IR crate is a zero-dependency neutral hub.** Every protocol translates to/from IR, never directly to each other — that's how four protocols × N providers stays O(M+N) instead of O(M×N).
- **TensorZero is isolated behind a single kernel boundary** (`fflocore-kernel`). The rest of the codebase never touches TensorZero types directly; it talks to a stable `ReliabilityKernel` trait. Upgrading TensorZero means changing one pinned git rev + re-checking the lift/downgrade golden tests.

The **AGPL boundary** is sacred: proprietary value (the semantic-routing classifier, the reversible-PII vault) is designed to sit behind clean-room/self-built implementations, and `new-api` is only ever read as a reference — never linked.

---

## 5. Crate map — where things live

The workspace is 15 crates under `crates/`:

| Crate | Layer | What it does |
|-------|-------|--------------|
| `fflocore-types` | — | Shared core types (`OrgId`, etc.) |
| `fflocore-ir` | L1 | Protocol-neutral Intermediate Representation (zero-dependency hub) |
| `fflocore-gateway` | L0 (assembly) | The binary: axum routes, ingress, admin API, state wiring (~the system's assembly point) |
| `fflocore-kernel` | L4 | TensorZero isolation layer (`ReliabilityKernel` trait + embedded kernel + IR↔TZ lift/downgrade) |
| `fflocore-guardrail` | L2 | PII detection (6 classes), redact/mask/hash/reversible, jailbreak + output moderation, streaming |
| `fflocore-routing` | L3 | Conditional predicate trees + semantic cost routing (in-process embedding); off/shadow/live |
| `fflocore-tenancy` | L5 | Org→Team→Project→VirtualKey model; **`OrgScope`** = the single row-level-isolation choke point |
| `fflocore-secrets` | L5 | Credential backends (File / Vault KV v2); 0 plaintext keys; per-tenant dynamic injection |
| `fflocore-metering` | L5 | Five-dimension cost (input/output/cached/cache-write/reasoning), tiered prices, budgets, rate limit, alerts, append-only ledger, **read-side reconcile** |
| `fflocore-providers` | supply | Compile-time matrix of 44+ providers (single source of truth) |
| `fflocore-discovery` | supply | Three-layer data merge (manual override > offline seed models.dev/LiteLLM > endpoint probe); price provenance |
| `fflocore-config` | supply | Config + routing-policy parsing |
| `fflocore-audit` | L6 | Append-only audit (Rust trait + DB trigger double-defense; even owners can't UPDATE/DELETE) |
| `fflocore-observability` | L6 | Metrics facade + Prometheus `/metrics` + OTLP tracing (W3C traceparent) |
| `fflocore-retention` | L6 | Tiered content retention (off/metadata→ClickHouse / full→S3) + GDPR cascade delete |

Front-end admin console lives in `console/` (React 18 + Vite, no UI-framework dependency). Deployment assets in `deploy/` (Helm chart) and the root `docker-compose*.yml` / `Dockerfile`.

---

## 6. Request lifecycle — how a call flows

```
inbound request (Chat | Responses | Anthropic | Gemini)
  → L0 auth: VirtualKey (SHA-256 hash lookup; one key works across all 4 protocols)
  → L2 guardrail.pre: PII redact (snapshot kept for later restore)
  → L3 routing: conditional + semantic decide (off/shadow/live); never errors — falls back to entry model
  → L5 gate: budget (hard cap → 402) + rate limit (RPM/TPM → 429); fail-open on backend failure
  → downgrade IR → TensorZero Input
  → L4 kernel: TensorZero calls upstream provider with ordered fallback + retries
  → lift TensorZero response → IR
  → L2 guardrail.post: output moderation + PII restore
  → emit response in the caller's protocol (SSE if streaming)
  → async side-paths (fire-and-forget): metering ledger write, content retention, audit
```

Two things to remember: routing **never fails the request** (a dead router just means "use the requested model"), and metering/retention are **eventually consistent** side-paths (a ClickHouse outage doesn't break the call; the money is still charged, content may be missing — this boundary is documented, not a bug).

---

## 7. Where we are — progress

FFLOCore has shipped P0 through P3 and most of P4. Milestone status:

| Phase | Goal | Status |
|-------|------|--------|
| **P0** Foundation / de-risking | License + TensorZero embeddability | ✅ Done |
| **P1** MVP | Four-protocol IR + multi-provider + reliability + reasoning policy | ✅ Done (44-provider matrix, consistency + live smoke) |
| **P2** Multi-tenant governance | RBAC + tenancy + ledger + budgets + KMS | ✅ Done |
| **P3** Intelligence & compliance | Guardrails/PII + semantic routing + audit/observability | ✅ Done (in-process engines; ADR 0006/0007) |
| **P4** Hardening & platform | Tiered retention + GDPR/SOC2 + IR lossless + self-serve UI + HA | 🔵 Mostly done |
| **P5** Data assets | Turn retained corpus into mineable assets | 🆕 Partially: read layer (P5.1) ✅ & extraction base (P5.2a) ✅ shipped; **mining cost-reduction (P5.2b) is the only big feature still unimplemented** (designed, gated on a spike) |

**The single most useful "what's done vs not" reference is [`pilot-readiness.md`](pilot-readiness.md)** — a live capability matrix kept in sync with `main`. As of the latest refresh, the project is **pilot-ready and, apart from P5.2b, fully closed across the PRD**. Recently completed GA-tier tail items: read-side cost reconciliation (`F4.6`, `GET /admin/reconcile`), routing-drift monitoring (`F8.4`), and a multi-region HA runbook.

---

## 8. Conventions you MUST know before touching code

These are load-bearing across the whole codebase — violating them causes real incidents:

- **fail-closed for money & secrets; fail-open for side-paths.** Unpriced model → 402; credential-backend failure → 503 (never silently fall back to a shared key); no token → 403; config drift → refuse to delete; no `DATABASE_URL` → refuse to start. But routing fallback, sink degrade, and OTLP failures **fail open** (availability first). "Which side is hard, which is soft" is consistent library-wide.
- **Row-level isolation has a single choke point: `OrgScope`** (`fflocore-tenancy`). Every query is forced through `WHERE org_id = $`. Never open your own connection pool or write raw tenant SQL — go through `OrgScope` so isolation can't be forgotten in a handler.
- **Never sum across currencies.** The ledger can hold mixed CNY/USD; cost views bucket by currency and never add them.
- **AGPL red line.** `new-api` / `one-api` are clean-room *references* only — never link or copy their code. This is enforced in `deny.toml` and documented in four places.
- **Native CNY prices are keyed by the matrix `provider_key`**, not the models.dev slug — otherwise the catalog/billing can't find the price.
- **Default retention tier is `metadata`** (no req/resp/thinking bodies stored). The `full` archive (→ S3) is per-tenant opt-in and must be explicitly enabled.
- **VirtualKey is hash-stored and never reveals the upstream provider key.** One vkey authenticates all four protocols. IDs are server-minted and opaque (`vk_…`), secrets are `sk_…`.

---

## 9. Getting started — build, test, run

```bash
cargo build       # compile
cargo test        # tests (DB-touching integration tests need PG/Redis/CH and run with --ignored)
cargo clippy      # lint
```

- **Local dev stack** (Postgres / Redis / ClickHouse / MinIO) comes up via the root `docker-compose*.yml`. The gateway binary is then started against it (fail-closed auth mode when `DATABASE_URL` is set).
- **国内 network prerequisite:** the Rust path *must* configure a crates.io mirror (rsproxy.cn / USTC) + `git-fetch-with-cli`, or ~475 transitive crates won't download. This is a real operational gate the Go path didn't have.
- **Shared cargo target caveat:** builds use a shared `~/.cargo-target`. Stale-rlib false failures can appear; `cargo clean -p <crate>` cures them. Also be aware background `cargo`/`rustc` processes can interleave their output into a foreground shell — redirect heavy/long builds to a file (`cmd > /tmp/x.out 2>&1`) and read the file.
- There are project-specific workflow skills (dev-stack startup, test-suite conventions, model onboarding) — ask the team for the `fflocore-*` skills.

---

## 10. Documentation map — where to read more

| Doc | What it covers |
|-----|----------------|
| [`PRD.md`](PRD.md) | Product requirements — WHAT/WHY, the eight modules + module ⑨ (P5), milestones |
| [`architecture.md`](architecture.md) | System architecture — L0–L6 layering, data/control split, TensorZero topology, AGPL boundary |
| [`system-design.md`](system-design.md) | Sequence diagrams, core data models (Org→Team→Project→VKey), IR schema |
| [`tech-doc.md`](tech-doc.md) | Engineering details — crate selection, dependency-graph trimming, mirrors, KMS |
| [`task-list.md`](task-list.md) | Implementation cards, batch scheduling, exit criteria |
| [`pilot-readiness.md`](pilot-readiness.md) | **Live capability matrix** — the authoritative "what's done vs pending" |
| [`p5-data-asset-prd.md`](p5-data-asset-prd.md) | The P5 data-assetization line (read layer / knowledge base / mining) |
| [`codebase-analysis-2026-06-11.md`](codebase-analysis-2026-06-11.md) | Per-crate deep analysis with highlights & risks |
| `docs/adr/` | Architecture Decision Records (e.g. 0003 retention stack, 0006 guardrail, 0007 routing, 0009 RBAC) |
| `docs/runbooks/` | Operational runbooks (backup/recovery, incident response, routing-drift, multi-region HA) |
| `docs/soc2-control-mapping.md`, `security-governance.md` | Compliance mapping & governance |

> Most of the above are currently written in Chinese. If you can't read them, this onboarding file plus `pilot-readiness.md` (matrix) will get you oriented; ask the team to prioritize translating the doc you need.

---

## 11. Glossary

- **FFLOCore** — this project; the LLM gateway / hub layer.
- **FFLO / Artes (百艺) / FFLOWork (工肆)** — the product family; Artes = app/skill layer, FFLOWork = agent workstation, FFLOCore = model hub.
- **IR** — Intermediate Representation; the protocol-neutral hub all conversions go through.
- **VirtualKey (vkey)** — a tenant-scoped API key (auth + attribution + rate-limit in one); never exposes the real upstream key.
- **OrgScope** — the single enforcement point for tenant row-level isolation.
- **TensorZero** — the embedded Apache-2.0 reliability kernel (fallback/retries); isolated behind `fflocore-kernel`.
- **shim vs native adaptor** — most Chinese providers are reached via an OpenAI-compatible *shim* (fast but lossy); high-frequency/high-quirk ones get upgraded to *native* adaptors.
- **tiers** — context-length price tiers (whole-request tier switch, matching Chinese vendors' published pricing).
- **Guardrail** — the pluggable pre-redact + post-moderate content-safety chain.
- **Retention tiers** — `off` / `metadata` (→ClickHouse) / `full` (req/resp/thinking → S3).

---

*Welcome aboard. Start with §1–§4 for the mental model, skim `pilot-readiness.md` for current status, then read the ADRs for the crate you'll work in.*
