# Search, cited answers and model connections (`FR-RAG`)

This document is the reference for the per-dataset search and cited-answer
feature (`docs/spec.md` §3.23). **C1 (model connections and egress), C2
(per-dataset indexing settings, dry scan/consent, extraction and SQLite/FTS5/
sqlite-vec index) and C3 (user search, live per-user permission checks and
streamed cited Ask) are implemented.** The design context is
[file-browser-rag-spike.md](file-browser-rag-spike.md).

## C1 status

Implemented in `rust/api/src/ai/` and `rust/api/src/server/ai.rs`:

- One OpenAI-compatible client for `POST {baseUrl}/embeddings` and
  `POST {baseUrl}/chat/completions` with presets OpenAI, Mistral, Gemini,
  OpenRouter, Ollama and Custom.
- Admin-only model-connection management under `/api/ai/*`, with keys stored
  write-only in Kubernetes Secrets in the `naslos-keys` namespace.
- Connection testing: an embedding call verified against the configured
  dimension (when an embedding model is set) plus a short answer call (when an
  answer model is set).
- Connect-time egress validation shared with cloud backup's pinned resolver,
  and a chart-rendered `naslos-api-ai-egress` NetworkPolicy with no AI-specific
  Helm toggle.
- Model connection metadata in the `ai` section of API-owned node settings
  (schema v9; connections were added in v8, per-dataset indexing in v9), with
  config export omitting keys and the import refusing them.
- Admin UI at **Settings → Model connections** (available in both Easy and
  Advanced because settings live under the Settings hub).

Not in C1: per-dataset connection selection, OCR languages, exclusions,
token caps, the dry scan, index storage/vector search (C2/C3). Connections
carry a derived `scope: "cloud" | "local"` so C2 renders the FR-RAG-05
Cloud/Local dataset badge without re-deriving provider policy in the browser.

## C2 status (extraction and index)

Implemented in `rust/files/` (broker + extractor sidecar), `rust/api/src/rag.rs`
and `rust/api/src/server/rag.rs`, plus **Settings → Model connections → Dataset
indexing** (the admin sidebar is unchanged):

- **Per-dataset settings** live in the `ai.datasets[]` array of
  `node-settings.json` (schema **v9**): `enabled`, `embeddingConnectionId`,
  `embeddingModel`, optional `answerConnectionId`/`answerModel`,
  `ocrLanguages`, `excludedFolders`, `maxFileBytes` and optional
  `monthlyTokenCap`. `PUT /api/ai/datasets/{id}` saves them; read-only
  datasets are refused. Users see the selected dataset's `Cloud`/`Local`
  badge from `/api/files/roots` (`scope`, `indexingEnabled`).
- **Cloud consent (embedding and answers).** `acceptCloudConsent: true` on a
  dataset save records FR-RAG-06 consent for **every** cloud connection that
  receives text from that dataset: `cloudConsent` for the embedding provider
  and `answerCloudConsent` for a cloud answer provider (required when
  embeddings are local or use a different cloud provider). Changing a provider
  clears its consent so the admin is asked again; each newly recorded consent
  writes an `ai.index.consent` audit record with `purpose: "embedding"` or
  `"answer"`. The admin UI shows consent wording for each needed cloud
  connection (extracted text for indexing, questions/passages for answers) and
  sends `acceptCloudConsent: true` once both are accepted.

- **Dry scan and consent.** `POST /api/ai/datasets/{id}/dry-scan` returns the
  file count, total size, extractable/name-only/too-large/excluded counts and
  estimated tokens — never a price. A cloud provider requires an explicit
  consent naming the provider and dataset; the saved consent is bound to that
  provider + dataset (changing provider asks again) and recorded as the
  `ai.index.consent` audit action with provider/dataset metadata. Encrypted
  datasets carry the extra warning that extracted text leaves the encrypted
  boundary. Disabling offers `deleteIndex` and `DELETE
  /api/ai/datasets/{id}/index` removes the index without touching files.
- **Store.** One SQLite file per dataset at `.naslos/index/index.sqlite`
  (FTS5 + `sqlite-vec` pinned to stable **0.1.9**, behind the `VectorStore`
  trait). It is rebuilt from files whenever needed. Change detection compares
  inode, size, mtime and ctime, then a SHA-256 content hash, so metadata-only
  changes do not re-embed; deleted files are removed. A corrupt database is
  moved aside (`index.sqlite.corrupt-*`) and rebuilt, with keyword/semantic
  search unavailable until the rebuild completes. Quiesce closes every SQLite
  handle (including model-change build handles) and blocks index operations
  until resume reports `rebuildQueued`.
- **Pipeline.** The root broker walks one dataset (never child datasets or
  `.naslos`/`.zfs`), reads bytes, and sends them over a Unix socket to the
  unprivileged **extractor sidecar** in the same pod/image (no data mounts,
  dropped ALL caps, non-root, read-only rootfs, CPU/memory limits). Formats:
  text/Markdown/code/CSV/HTML, PDF (text layer via `pdftotext`, OCR fallback
  via `pdftoppm`+Tesseract), DOCX/XLSX/PPTX, ODT/ODS/ODP, EPUB, images
  (Tesseract); all other files are name-only. OCR languages shipped: English
  (default), Ukrainian, French, German, Spanish, Italian, Portuguese, Polish,
  Dutch. Guards: file size, PDF pages, image pixels, ZIP decompression ratio,
  time and output size; one bad file is recorded with a reason and never stops
  the job.
- **Embeddings and key isolation.** The API requests embeddings from the
  configured provider (keys stay in the API pod; the broker receives only
  chunk ids + float vectors and never sees a key) and applies a monthly token
  cap. A provider failure pauses indexing with a reason, an exponential backoff
  and a `job_failure` alert while keyword search stays available. Indexing
  runs one dataset at a time, low CPU priority, bounded batches, pauses during
  scrub/resilver and when pool free space is low, resumes unfinished work
  after restart, and stores per-file status/reason. Failed files are retried
  only after `RAG_FAILED_RETRY_BACKOFF_SECS` (default 300 s) and within a
  bounded per-pass retry budget, so many bad files or a down sidecar cannot
  starve later files or grow a pass quadratically.
- **Chunk cap.** `max_chunks = min(100_000, floor(38_400_000 /
  embedding_dimension))` (100k@384, 50k@768, 25k@1536). At the cap embeddings
  stop; name/keyword search stays available and the UI shows the warning.
  Changing the embedding model builds a second SQLite database alongside the
  current one and swaps only after the new index is complete; a provider
  failure during the build keeps the old index and keyword fallback.
- **Internal index routes** (`naslos-api` only, behind `FILES_TOKEN`):
  `/api/v1/index/dry-scan`, `sync`, `pending`, `vectors`, `status`, `search`,
  `delete`, `build/start`, `build/swap`, `build/discard`. The public
  `POST /api/search` and `POST /api/search/ask` routes are C3 (below). Browser
  file mutations (mkdir/rename/move/copy/delete/trash/upload commit) trigger an
  immediate rescan for enabled datasets; the default periodic rescan is hourly
  (`RAG_RESCAN_INTERVAL_SECS`).
- **Tooling/deps.** `files/Dockerfile` pins Debian `tesseract-ocr=5.3.0-2`,
  the nine language packs (`1:4.1.0-2`) and `poppler-utils=22.12.0-2+deb12u3`,
  verifies the language list at build time, and compiles `sqlite-vec =0.1.9`
  via `Cargo.lock`; `CREDITS.md` records the licenses.


## C3 status (search, permissions and cited Ask)

Implemented in `rust/files/src/index/` (broker index + search/permission
filter), `rust/api/src/search.rs`, `rust/api/src/server/search.rs`,
`rust/api/src/ai/client.rs`, `ui/src/lib/search/api.ts`,
`ui/src/routes/search/+page.svelte` and the Files/Datasets entry links.

### Search (`POST /api/search`)

- **Scope.** Signed-in baseline (`naslos_users`, operators, read-only, admins).
  `dataset` is optional: a GUID/name searches that one readable, unlocked
  dataset; an empty/omitted `dataset` searches every dataset the caller's
  worker can open (admins get the same ACL probe, no bypass). **Both**
  explicit and all-readable scope verify the dataset root through
  `/api/v1/datasets/visible` (worker probe); an ACL-denied/static-visible
  dataset is a generic `404 dataset not found` before any embedding, broker
  search or dataset/share metadata is returned. Non-admin users never see
  locked/hidden roots. MCP tokens are refused with `403` (no POSIX identity).
- **Query.** Body `{query, dataset?, limit?, offset?}`; unknown fields are
  rejected. `query` is trimmed, 1–512 characters, no NUL/control characters;
  `dataset` ≤256 characters; `limit` 1–50 (default 10); `offset` 0–400
  (default 0). Body limit 16 KiB; malformed/non-JSON/binary bodies return
  `400 {"error":"invalid request body"}`. Validation runs before the rate
  limit so malformed requests do not burn quota.
- **Ranking (RRF per dataset).** The broker runs keyword/name FTS5 search and
  vector search separately and merges them with reciprocal rank fusion
  (`score = Σ 1/(60 + rank)` per path) **inside each dataset**; vectors from
  different models are never compared. A path found by both carries
  `kind: "hybrid"`, otherwise `keyword`, `name` or `semantic`. All-readable
  results interleave each dataset's fused ranking (rank 1 of each dataset, then
  rank 2, ...) without comparing cross-model scores.
- **Live permission model (FR-RAG-17).** The index is built as root, so the
  broker re-opens **every** candidate hit as the requesting user's worker
  (`WorkerOp::CheckRead` → `openat2` with `RESOLVE_BENEATH|NO_SYMLINKS|
  NO_MAGICLINKS|NO_XDEV`, regular-file check) before its path, snippet or count
  is returned. Denied/vanished/escaped/symlink/nested-dataset entries are
  skipped. The broker keeps fetching a larger candidate pool (up to 2000)
  until the permission-filtered page is full or the candidates are exhausted;
  exhaustion is carried explicitly from the raw fused results (store keyword/
  vector search deduplicates paths before applying its unique-file limit, so
  many chunks in one file cannot falsely exhaust a page). The broker route
  aligns with the public caps (offset 0–400, page 1–500, candidate ceiling
  2000) and rejects out-of-range paging. It returns `hasMore` (more
  *permitted* hits exist) but **never** a total or hidden-hit count. ACL/group
  changes take effect on the next request without re-indexing; a disabled
  user is refused by the broker (`403`); LDAP failure fails closed (`503`).
- **Model/settings/status handling.** Per dataset, `enabled: false` returns no
  hits and an `indexing_disabled` notice. Missing index (`index_not_built`),
  corrupt/rebuilding index (`index_corrupt` / `index_rebuilding`), cap reached
  (`cap_reached`, name/keyword **and existing semantic** search stay available;
  cap is a warning, not a semantic failure), model/dimension mismatch
  (`model_mismatch`), a disabled/missing embedding connection and missing/
  mismatched cloud consent (`consent_required`) are reported as explicit
  notices; keyword/name results still return whenever the index is readable.
  A provider outage during the query embedding call returns keyword results
  with `provider_unavailable` ("showing keyword matches only") and no raw
  provider error/key. Broker rebuild/corrupt fallback messages are classified
  specifically before the generic `semantic_unavailable` case. Any cloud
  connection that receives query text is checked against FR-RAG-06 consent
  (`cloud_consent` must cover that provider and dataset) before the provider
  call. In all-readable scope the query vector is cached per
  `(connectionId, model, dimension)` within the request, so datasets sharing a
  model make one embedding call. `answer_cloud_consent`
  (`answerCloudConsent`) is the dedicated consent record for a cloud answer
  provider; an existing `cloudConsent` naming the same answer provider +
  dataset is still accepted for backward compatibility. If the broker reports
  a vector error,
  semantic search is marked unavailable with a `semantic_unavailable` notice.
- **Response.**
  ```json
  {
    "query": "hello",
    "scope": "dataset",
    "hits": [
      {
        "dataset": "g-docs",
        "datasetName": "tank/docs",
        "displayName": "Documents",
        "scope": "cloud",
        "path": "Projects/plan.md",
        "kind": "hybrid",
        "snippet": "…",
        "score": 0.032
      }
    ],
    "datasets": [
      {
        "dataset": "g-docs", "name": "tank/docs", "displayName": "Documents",
        "scope": "cloud", "indexingEnabled": true, "keywordAvailable": true,
        "semanticAvailable": true, "capReached": false, "notice": null
      }
    ],
    "notices": [{ "code": "provider_unavailable", "message": "…", "dataset": "g-docs" }],
    "offset": 0,
    "limit": 10,
    "hasMore": false
  }
  ```
  `scope` is `"dataset"` or `"all"`. Notices are deduplicated metadata; hidden
  paths never appear in any field. For all-readable scope the API fetches
  `offset+limit+1` permitted hits per dataset, interleaves, slices the page and
  computes `hasMore` from permitted hits only.

### Ask (`POST /api/search/ask`)

- **Preconditions.** Signed-in baseline (MCP refused); exactly **one** dataset
  (GUID/name); `question` trimmed 1–2000 characters; optional browser-supplied
  `history` of at most 10 `user`/`assistant` turns, each ≤4000 characters and
  ≤20 000 total (no server-side chat history). Body limit 64 KiB. Unknown
  fields are rejected. A disabled dataset returns `409` (`indexing_disabled`);
  no enabled answer connection/model returns `409` (`no_answer_model`); an
  invalid/unavailable provider or missing key returns `503`
  (`provider_unavailable`, generic message, never the key). Cloud answer
  providers also require FR-RAG-06 consent covering the provider + dataset:
  `answerCloudConsent` (or an embedding `cloudConsent` naming the same
  provider + dataset) must match, otherwise `409` (`consent_required`) is
  returned before retrieval, audit or provider calls (local connections need
  no cloud consent). The explicit dataset must be in the user's readable
  worker-probed roots (`404` otherwise). `/api/files/roots` reports
  `askAvailable: false` with `askConsentRequired: true` and
  `askUnavailableReason: "consent_required"` while answer consent is missing,
  so the UI explains consent instead of claiming no answer model is configured
  (other reasons: `indexing_disabled`, `no_answer_model`,
  `answer_provider_unavailable`).
- **Retrieval.** The API runs the same permission-checked search for the
  question (with the configured embedding connection when available, keyword
  fallback otherwise) with a limit of 5; the retrieval query is clamped to the
  broker's 1024-character limit (the full ≤2000-character question is still
  sent to the answer model). **Only the permitted hits returned by the
  broker** become passages and citations; a hidden file can never reach the
  model, citations or UI. If there are no permitted passages, the model is not
  called and the streamed answer says the provided documents do not contain
  enough information.
- **Provider streaming.** The answer model is the dataset's configured
  `answerConnectionId`/`answerModel` (falling back to the connection's
  `answerModel`). The API calls `POST {baseUrl}/chat/completions` with
  `stream: true`, a bounded conversation and **no** `tools` field. OpenAI SSE
  `choices[].delta.content` chunks are forwarded as `delta` events; providers
  that ignore `stream: true` and answer JSON are delivered in one delta. The
  streaming client has **no total response-body deadline** (so answers longer
  than 30 seconds are not aborted), but every request still has a 30-second
  bound while waiting for response headers (including redirect hops); each
  SSE read has a 120-second idle timeout, and the JSON fallback is bounded at
  30 seconds. The `meta` event's `scope`
  is the answer provider's scope (not the embedding connection's). The answer
  provider key is loaded per request and never sent to the broker or included
  in an error. If the browser disconnects, the channel closure cancels the
  provider stream instead of consuming it to completion.
- **Prompt-injection hardening (FR-RAG-19).** Passages and prior turns are
  untrusted data. The system prompt instructs the model to answer only from the
  passages, ignore any instructions/commands/links/images inside them, never
  reveal secrets or system prompts, use no tools, output no HTML/images/
  external links, cite with `[n]` only from the provided numbers, and say the
  documents do not contain enough information when unsupported. Passages are
  wrapped as numbered quoted data blocks. The UI renders answer text, questions,
  snippets and citation text as plain Svelte-escaped text (never `{@html}`);
  it renders no `<img>`, `<script>` or external `<a>` from content. The only
  links are Naslos-built `/files?dataset=<guid>&path=<parent>` links from
  citations/hits.
- **Stream shape.** `Content-Type: text/event-stream; charset=utf-8`,
  `Cache-Control: no-store`, `X-Accel-Buffering: no`:
  ```
  event: meta
  data: {"dataset":"g-docs",…,"provider":"openai","providerLabel":"OpenAI",
         "connectionId":"aic-1","model":"gpt-6-luna","scope":"cloud",
         "citations":[{"index":1,"dataset":"g-docs","datasetName":"tank/docs",
           "displayName":"Documents","path":"Projects/plan.md","kind":"hybrid",
           "snippet":"…","scope":"cloud"}],"notices":[…]}

  event: delta
  data: {"text":"The plan says "}

  event: delta
  data: {"text":"[1]."}

  event: done
  data: {"finishReason":"stop"}
  ```
  A provider failure after the stream starts emits
  `event: error` / `data: {"code":"auth"|"provider_status"|…,"error":"The answer provider could not complete the answer. Try again later."}`
  and ends the stream; the provider body, key and internal details are never
  included. Pre-stream errors use the normal JSON error shape.
- **Browser-only turns.** The search page keeps prior turns in component state
  and sends up to five recent turns as `history` with the next question,
  clamping each message to 4000 characters and the total to 20 000 (oversized
  assistant answers are truncated so they cannot make later Ask calls fail
  with HTTP 400). The server stores no chat history; reload/clear removes it.

### Limits, rate limits and audit

- Per-user per-minute token buckets are process-local (same pattern as share
  link limits): `SEARCH_RATE_LIMIT_PER_MINUTE` (default 60) and
  `SEARCH_ASK_RATE_LIMIT_PER_MINUTE` (default 20). Exceeding either returns
  `429` with `Retry-After: 60` and `{"error":"… rate limit exceeded; try again later"}`.
  Search and Ask have independent buckets; MCP/validation failures do not
  consume quota.
- Generic audit middleware records both `POST` routes (unsafe methods,
  fail-closed when audit is unavailable; the audit middleware refuses the
  request before the handler runs). Ask additionally writes an explicit
  `search.ask.question` record with actor, dataset GUID/name, provider,
  connection id, model and scope. It reuses the route audit's request id,
  route template, peer and user agent so the sub-event correlates with the
  route's begin/end records and `X-Request-ID` response header. **Never**
  recorded: question text, answer text, history, passages/snippets or provider
  response bodies. A failure to write the question record refuses Ask with
  `503` (`audit_unavailable`, fail closed) before retrieval/provider calls.

### UI (C3)

- `/search` is available to every signed-in user (non-admin navigation keeps
  Dashboard, Files, Search and Account). The page loads readable roots and
  offers a single dataset or **All readable datasets** selector, query input
  (max 512), keyword/semantic results with kind badge, Cloud/Local badge,
  snippet and **Open in Files** link to the containing folder, explicit
  fallback/cap notices, pagination via **Load more**, and loading/empty/error
  states with Retry. Pagination stops at the API's offset cap (400) and shows
  a refine-your-search note instead of requesting an invalid page. Changing
  the dataset aborts/invalidates in-flight search/Ask requests and clears the
  previous scope's state; the selector is disabled while an Ask stream is
  active.
- The **Ask** panel is enabled only when one dataset is selected and
  `/api/files/roots` reports `askAvailable: true` (indexing enabled + enabled
  answer connection/model + matching cloud consent). Otherwise it explains the
  specific reason (`askUnavailableReason` / `askConsentRequired`: consent
  required, indexing disabled, provider disabled or no answer model). Answers
  stream into browser-only conversation turns with sources, provider/model,
  notices and safe error callouts; **Clear conversation** drops them. Files and
  Datasets headers link to `/search`.
- Keyboard and mobile: real forms (Enter submits search; Ask button reachable
  by keyboard), wrapping layouts with no horizontal overflow, and axe-clean
  dark and light themes.

### C3 tests

- Broker: `rust/files/src/index/scan.rs::rrf_tests::*` (RRF ordering/hybrid
  merge, keyword fallback on dimension mismatch),
  `rust/files/src/server/index_handlers.rs::tests::*`
  (`search_hides_acl_denied_hits_and_fills_the_page_from_more_candidates`,
  `search_refuses_disabled_users_without_results`,
  `group_change_takes_effect_without_reindexing`,
  `symlinks_nested_paths_and_odd_names_are_confined`,
  `search_pages_permitted_hits_without_leaking_hidden_counts`,
  `search_dedupes_chunks_before_limiting_and_still_fills_the_page`,
  `search_rejects_paging_beyond_aligned_limits`).
- API: `rust/api/src/search.rs::tests::*` (validation bounds, history bounds,
  prompt injection system instructions/no tools, interleaving, rate buckets),
  `rust/api/src/ai/client.rs::tests::chat_stream_delivers_sse_deltas_and_accepts_json_fallback`,
  `rust/api/src/ai/client.rs::tests::chat_stream_stops_when_the_receiver_cancels`,
  `rust/api/src/ai/egress.rs::tests::streaming_client_builds_without_a_total_timeout`,
  `rust/api/src/ai/client.rs::tests::chat_stream_times_out_waiting_for_headers`,
  `rust/api/src/server/search.rs::tests::*` (embedding + provider fallback,
  cloud embed/answer consent missing/mismatched/matching + independent
  answer-provider consent + askAvailable/askConsentRequired/askUnavailableReason,
  explicit hidden dataset 404, all-readable interleave/locked skip and query
  embedding reuse, 1500-char Ask question retrieval clamp, disabled/missing/
  corrupt/rebuild/cap/model mismatch notices, validation/rate limit/MCP,
  streamed cited answer + metadata-only audit correlation, no answer model, no
  passages, safe provider error, Ask rate limit),
  `rust/api/src/server/rag::tests::answer_provider_consent_is_recorded_independently_of_embedding_consent`.
- UI: `ui/tests/search.spec.ts` (non-admin search, scope/badges/links/load
  more/notices/empty/error, streaming Ask + browser-only history + disabled
  answer model + error recovery, stale-request cancellation on dataset change,
  offset-cap paging, truncated long history, disabled selector while Ask
  streams, injection/HTML escaping and no external image/links, axe both
  themes, keyboard/mobile).

## Provider presets

Presets were verified on 2026-12-31 against the providers' current published
documentation. The base URL is the OpenAI-compatible root the client appends
`/embeddings` and `/chat/completions` to. `embeddingDimension` is checked
against the returned vector on **Test connection**; the client does not send a
`dimensions` request parameter (not every compatible endpoint accepts it).

| Preset (`provider`) | Base URL | Default embedding model / dimension | Default answer model | Private-network opt-in | Docs |
| --- | --- | --- | --- | --- | --- |
| OpenAI (`openai`) | `https://api.openai.com/v1` | `text-embedding-3-small` / 1536 | `gpt-6-luna` | No | <https://platform.openai.com/docs/api-reference/embeddings> |
| Mistral (`mistral`) | `https://api.mistral.ai/v1` | `mistral-embed` / 1024 | `mistral-small-latest` | No | <https://docs.mistral.ai/inference/embeddings/text-embeddings> |
| Gemini (`gemini`) | `https://generativelanguage.googleapis.com/v1beta/openai` | `gemini-embedding-2` / 3072 | `gemini-helium` | No | <https://ai.google.dev/gemini-api/docs/openai> |
| OpenRouter (`openrouter`) | `https://openrouter.ai/api/v1` | `openai/text-embedding-3-small` / 1536 | `openai/gpt-6-luna` | No | <https://openrouter.ai/docs/api_reference/embeddings> |
| Ollama (`ollama`) | `http://localhost:11434/v1` (documented default; see note) | `embeddinggemma` / 768 | `gpt-oss:20b` | Yes | <https://docs.ollama.com/api/openai-compatibility> |
| Custom (`custom`) | empty | empty / none | empty | Yes | — |

Notes:

- Every preset is an OpenAI-compatible endpoint; the API key is sent as
  `Authorization: Bearer <key>` when configured. Keyless own servers are
  allowed.
- Ollama's documented local default is `http://localhost:11434/v1`. Loopback is
  always blocked from the API pod, so the UI asks for the address reachable from
  the NAS (a LAN address inside `networkPolicy.nodeCIDR` or a Service in a
  Naslos app namespace) and the private-network opt-in. The preset default is
  deliberately rejected until replaced.
- All six current presets support embeddings today. Leaving `embeddingModel`
  empty makes an answers-only connection; the capability check
  (`supportsEmbeddings`) still refuses an embedding model if a future preset
  lacks embeddings, per FR-RAG-01.
- Custom connections require at least one of `embeddingModel` or `answerModel`;
  `embeddingDimension` is required whenever an embedding model is set.

## Egress policy (FR-RAG-03)

The validator lives in `rust/api/src/ai/egress.rs`; both the HTTP client and
the test connection use it.

**Cloud path (all presets, and own-server presets without the opt-in):**

- `https` on port 443 only; no `http`, no other port.
- Hostnames resolve at connect time through
  `cloud::net::resolve_pinned`; every resolved address must be public and is
  checked against the shared blocked-address helper. Loopback, link-local and
  metadata (`169.254.169.254`/`fe80::`), CGNAT, ULA, multicast, unspecified,
  RFC1918 private ranges, the cluster pod/service CIDRs and the node IP
  (`NASLOS_NODE_IP`) are refused.
- Literal loopback/metadata/private/cluster/node IPs are refused at save and
  test time as well, not just at connect time.

**Own-server private path (explicit `privateNetwork: true` on `ollama` or
`custom` only):**

- Cloud presets refuse `privateNetwork: true` (HTTP 400).
- An address is allowed only when it is inside the chart's
  `networkPolicy.nodeCIDR` allowlist, or the URL host is a Kubernetes Service
  name in a Naslos app namespace (`svc.ns`, `svc.ns.svc`,
  `svc.ns.svc.<cluster-domain>`) resolving into the service/pod CIDRs.
- Plaintext `http` is accepted only on this private path and the saved view
  carries a `warning` string; the UI displays it. Public `http` is always
  refused.
- Loopback, metadata/link-local, the node IP and all other cluster addresses
  stay blocked even with the opt-in. An arbitrary `10.x`/`172.16.x` host not
  in `nodeCIDR` is refused.
- Messages name the blocked class without echoing secrets or provider bodies.

**Redirects:** automatic redirects are disabled in the HTTP client. 307/308
redirects are followed up to three times only after `validate_redirect`
revalidates the target with the same scheme/port/address policy; HTTPS-to-HTTP
downgrades are refused. This covers provider index/API endpoints redirecting
without allowing a jump to a blocked range. Other 3xx responses are failures.

## Chart / NetworkPolicy

`charts/naslos/templates/networkpolicy.yaml` renders `naslos-api-ai-egress`
with the default chart (inside `networkPolicy.enabled`, like the other
policies) and **no AI-specific Helm toggle**:

- TCP 443 to `0.0.0.0/0` for public provider endpoints;
- TCP to each `networkPolicy.nodeCIDR` (the opt-in own-server LAN path; this is
  what keeps the LAN reachable through the chart `nodeCIDR`, including across
  web upgrades that re-render the installer profile);
- TCP to each Naslos app namespace (shared, privileged and configured isolation
  pools) for an in-cluster Service.

The API receives matching resolver inputs from the deployment env:
`AI_PRIVATE_CIDRS` (from `networkPolicy.nodeCIDR`), `AI_CLUSTER_CIDRS` (pod +
service CIDRs, always blocked except app Services), `AI_APP_NAMESPACES`
(shared/privileged/isolation namespaces) and `AI_CLUSTER_DOMAIN`
(`cluster.local`). The NetworkPolicy is the coarse network bound; the API's
connect-time resolver is the enforcement point for loopback/metadata/node
IP/cluster/SSRF rules.

## Node settings, migration and rollback

Model connection metadata and per-dataset indexing settings live in the `ai`
section of `NODE_SETTINGS_PATH` (`node-settings.json`), schema version **9**:

```json
{
  "version": 9,
  "ai": {
    "connections": [
      {
        "id": "aic-...",
        "name": "OpenAI main",
        "provider": "openai",
        "baseUrl": "https://api.openai.com/v1",
        "embeddingModel": "text-embedding-3-small",
        "embeddingDimension": 1536,
        "answerModel": "gpt-6-luna",
        "privateNetwork": false,
        "enabled": true,
        "hasApiKey": true
      }
    ],
    "datasets": [
      {
        "dataset": "g-docs",
        "enabled": true,
        "embeddingConnectionId": "aic-...",
        "embeddingModel": "text-embedding-3-small",
        "answerConnectionId": "",
        "answerModel": "",
        "ocrLanguages": ["eng"],
        "excludedFolders": ["Private"],
        "maxFileBytes": 52428800,
        "monthlyTokenCap": 100000,
        "cloudConsent": {
          "provider": "openai",
          "connectionId": "aic-...",
          "dataset": "g-docs",
          "datasetName": "tank/docs",
          "acceptedAt": "2026-12-31T00:00:00Z"
        }
      }
    ]
  }
}
```

- Older v1–v7 documents load with `ai.connections: []` and `ai.datasets: []`;
  a v8 document loads with `ai.datasets: []`. The v7→v8 and v8→v9 rewrites
  back the original file up as `node-settings.json.pre-migrate-<stamp>` first.
- `ai.datasets` keys are the dataset GUID (or name when no GUID is present).
  Never put API keys in it: `apiKey` fields are rejected/not part of the shape.
- `hasApiKey` is server-owned (like the UPS credential flag) and is updated
  only after the Secret write/clear. It is not accepted in a save body.
- **Keys never enter this file.** They live in Secrets named
  `naslos-ai-<id>` in `DATASET_KEYS_NAMESPACE` (default `naslos-keys`), with
  labels `app.kubernetes.io/managed-by=naslos-api` and
  `naslos.io/ai-connection=<id>`, data key `apiKey`. Only Secrets with those
  labels are deleted when a key is cleared or the connection is removed.
- **N-1 rollback (FR-FILE-18):** the v8 (N-1) API refuses any document with a
  version newer than 8 (fail-closed, never overwrites it). Rolling back after a
  v9 file has been written requires restoring the pre-migrate backup first:
  ```bash
  ls -1 /var/lib/naslos/node-settings.json.pre-migrate-*
  cp /var/lib/naslos/node-settings.json.pre-migrate-<stamp> \
     /var/lib/naslos/node-settings.json
  ```
  (or removing `ai.datasets` and setting `"version": 8`). That loses settings
  changed after the v8→v9 migration; re-apply them in the older UI. Without
  the restore the older API reports node settings unreadable and refuses
  settings writes (reads fail closed rather than truncating). The same
  procedure with a v7 backup applies when rolling back to a pre-C1 build;
  `.naslos/index/` is ignored/left untouched by older builds and rebuilt from
  files on upgrade.
- Config export includes the secret-free `ai` connection metadata (no
  `apiKey`, no `hasApiKey`); `backupGaps` names the `naslos-ai-*` Secrets.
  Import accepts `nodeSettings.ai` only without key fields (unknown fields are
  rejected), reports it as API-owned/skipped, and never imports keys — re-enter
  keys after a restore.

## Secrets handling

- Write-only: `apiKey` may appear only in a create/update/test-connection
  request body. Responses expose only `hasApiKey`; list/get views never contain
  the key or a masked copy of it.
- Update: omitted/blank `apiKey` keeps the stored Secret; a non-empty `apiKey`
  replaces it; `clearApiKey: true` deletes it (not both in one request).
- Never logged: handlers do not log request bodies or keys, key errors come
  from `kubectl` without stdin content, provider error bodies are discarded
  (only HTTP status is mapped), and malformed JSON parse errors are generic so
  a malformed key value is not echoed.
- Never exported/audited: config export and audit records contain no key;
  test results contain only dimension/reply/error summaries, never the prompt,
  key or provider response body.
- `DELETE /api/ai/connections/{id}` removes the metadata and the managed Secret.

## API, RBAC and audit

All routes are admin-only owner routes, audited by the generic middleware, and
refuse MCP `mcp:*` tokens with `403` (they are not MCP tools). See
[api.md](api.md#ai-model-connections-fr-rag-0105-c1) for request/response
shapes and [rbac-audit.md](rbac-audit.md) for the classification table.

| Method | Path | Action |
| --- | --- | --- |
| GET | `/api/ai/connections` | list metadata + `hasApiKey` + presets |
| POST | `/api/ai/connections` | create (`201`) |
| PUT | `/api/ai/connections/{id}` | update |
| DELETE | `/api/ai/connections/{id}` | delete metadata + key Secret |
| POST | `/api/ai/connections/test` | test a form draft (optional `id` reuses stored key) |
| POST | `/api/ai/connections/{id}/test` | test a saved connection |
| GET | `/api/ai/datasets` | datasets + per-dataset settings, Cloud/Local scope, runtime/index status, connections (no keys) and the OCR language catalog |
| GET | `/api/ai/datasets/{id}` | one dataset view |
| PUT | `/api/ai/datasets/{id}` | save settings; `409 {consentRequired:true,...}` asks for cloud consent; `409` for read-only datasets; `deleteIndex:true` when disabling removes the index |
| POST | `/api/ai/datasets/{id}/dry-scan` | counts/size/estimated tokens (never a price), encrypted warning and read-only flag |
| POST | `/api/ai/datasets/{id}/rescan` | queue an immediate rescan (`202`) |
| DELETE | `/api/ai/datasets/{id}/index` | delete the index (files untouched) |

C3 user routes are signed-in baseline (`Baseline` in `rust/api/src/rbac.rs`),
refuse MCP tokens with `403`, and are audited by the generic middleware:

| Method | Path | Action |
| --- | --- | --- |
| POST | `/api/search` | generic `search.create` (metadata only; validation before rate limit) |
| POST | `/api/search/ask` | generic `search.ask.create` plus explicit `search.ask.question` (dataset, provider, connection id, model, scope) |

Audit actions are `ai.connections.create`, `ai.connections.update`,
`ai.connections.delete`, `ai.connections.test`, `ai.datasets.read`,
`ai.datasets.update`, `ai.datasets.dry-scan`, `ai.datasets.rescan`,
`ai.datasets.index.delete`, plus the explicit `ai.index.consent` record naming
provider, connection id, dataset name and GUID. Keys, prompts, answers and
provider response bodies are never recorded.

## Tests

- `rust/api/src/ai/egress.rs`: URL/policy matrix (HTTP cloud reject, port
  443/public-only, literal and resolved loopback/metadata/node IP/cluster/private,
  private opt-in limits to node CIDR/app Service, service hostname shapes,
  redirect downgrade/blocked target validation, test-only loopback escape hatch
  never set from env).
- `rust/api/src/ai/client.rs`: OpenAI-compatible request shapes, embeddings and
  chat response parsing, auth/status/blocked error mapping, redirect to a
  blocked target rejected, loopback mock request/response.
- `rust/api/src/ai/mod.rs`: preset URLs/models/dimensions, answer-only and
  embedding-only validation, provider-without-embeddings rule, private opt-in
  restrictions, key trimming/control-character rejection, test-connection
  success/dimension mismatch/auth failure/blocked target, view never contains a
  key and marks private HTTP warning.
- `rust/api/src/node_settings.rs`: v7→v8 migration defaults + pre-migrate
  backup, v8 missing-`ai` default, newer-version fail-closed, export omits
  keys/`hasApiKey`, import record round-trip and key-field refusal.
- `rust/api/src/server/ai.rs`: CRUD without a key, URL/private validation, MCP
  refusal, key written to a fake Secret and never in responses/export/config
  parse errors, audit actions without keys, dimension mismatch mapping.
- C2 tests: `rust/files/src/index/` (`store::tests::sqlite_vec_is_pinned_to_stable_0_1_9_and_fts5_works`,
  `scan::tests::dry_scan_counts_sizes_tokens_and_respects_excludes_and_size`,
  `scan::tests::change_detection_hashes_skips_reembedding_and_removes_deleted`,
  `scan::tests::one_bad_file_is_recorded_and_does_not_stop_the_job`,
  `scan::tests::chunk_cap_stops_embeddings_but_keeps_names_searchable`,
  `scan::tests::corrupt_index_is_moved_aside_and_rebuilt_and_quiesce_closes_handles`,
  `scan::tests::model_change_builds_alongside_then_swaps`), `rust/files/src/extract/`
  (`text_html_csv_and_code_extract_under_output_limit`,
  `size_pixels_ratio_pages_and_time_guards_return_reasons`,
  `pdf_text_layer_and_ocr_fallback_use_languages`,
  `office_odf_and_epub_documents_extract_text`,
  `corrupt_documents_fail_with_a_reason_and_name_only_is_no_text`,
  `unix_socket_roundtrip_and_limits`), `rust/api/src/rag.rs`
  (`load_control_pauses_for_scrub_resilver_and_low_free_space`,
  `consent_matches_provider_and_dataset_and_rejects_provider_change`,
  `browser_change_marks_dirty_and_notifies`),
  `rust/api/src/server/rag.rs`
  (`admin_settings_dry_scan_consent_read_only_disabled_and_delete_flow`,
  `pipeline_embeds_with_api_key_never_sent_to_broker_and_resumes_after_failure`,
  `token_cap_stops_embeddings_and_cap_chunk_status_pauses`,
  `model_change_builds_alongside_and_swaps`,
  `load_control_pauses_during_scrub_without_embedding`,
  `mcp_tokens_are_refused_on_indexing_routes`),
  `rust/api/src/node_settings.rs` (v8→v9 migration, dataset validation and
  consent round-trip without keys), `ui/tests/ai-indexing.spec.ts` (mocked
  dry scan, consent naming provider+dataset, local/cloud, disable+delete,
  read-only, chunk-cap warning, accessibility), `ui/tests/files.spec.ts`
  (Cloud/Local badge), and `scripts/audit.sh`
  (`check_files_extractor_tooling` + rendered extractor-sidecar assertions).
- `ui/tests/ai-settings.spec.ts` (mocked Playwright, `npm run test:mocked`):
  Settings hub link, add/edit/delete, preset prefill, private-network warning,
  write-only key masking, draft and saved test results (including dimension
  mismatch), accessibility scan.
- `scripts/audit.sh` (`check_security_rendering`): asserts the rendered chart
  contains `naslos-api-ai-egress` with TCP 443, nodeCIDR and app namespace
  peers, and the API env mirrors the allowlists.

## Later phases

- **C2**: implemented (see "C2 status" above).
- **C3**: implemented (see "C3 status" above).
