# UI design system

The web UI is Svelte 5 with **legacy syntax** (`export let`, `$:`, `on:`,
slots) and Tailwind v4 (JS config via `@config`). This document is the reference
for new pages and for the work packages that migrate the remaining pages. The
normative product requirements stay in [spec.md](spec.md); this file explains
how to build a screen that looks and behaves like the rest of the console.

## Principles

- **Data-dense technical console.** Small type, clear rows, compact controls,
  and no decorative chrome that pushes data off-screen.
- **Dark first.** Dark is the default theme; light is a persisted preference.
  Both themes are first-class and must pass WCAG 2.1 AA.
- **Theme through tokens.** Never hard-code a Tailwind shade that is not mapped
  in `ui/tailwind.config.js`. An unmapped shade keeps its fixed Tailwind value
  and stops flipping with `data-theme`.
- **One job per component.** Pages compose the shared components instead of
  re-implementing headers, dialogs, form labels, tables, loading/error/empty
  states, or confirmations.

## Tokens and theme

`ui/src/app.css` defines every token. Values are `R G B` triplets so Tailwind
can apply opacity modifiers (`bg-red-900/40`).

| Token | Role | Dark | Light |
| --- | --- | --- | --- |
| `--n-primary` | filled primary action (AA with white text) | `#2563EB` | `#2563EB` |
| `--n-secondary` | primary hover | `#1D4ED8` | `#1D4ED8` |
| `--n-accent` | focus ring, active nav accent | `#3B82F6` | `#2563EB` |
| `--n-dark` | page background / inset fields | `#0B1120` | `#F8FAFC` |
| `--n-surface` | cards, sidebar, modal | `#0F172A` | `#FFFFFF` |
| `--n-surface-raised` | table header, inset rows | `#111827` | `#F8FAFC` |
| `--n-border` | 1px separators / cards | `#1E293B` | `#E2E8F0` |
| `--n-border-strong` | form controls, hover borders | `#334155` | `#CBD5E1` |
| `--n-strong` | strongest text on a theme surface | white | `#0F172A` |
| `--n-link` | link / accent text | `#60A5FA` | `#1D4ED8` |

Semantic surface variables (`--n-ok-bg`, `--n-ok-text`, `--n-warn-*`,
`--n-bad-*`, `--n-info-*`, `--n-neutral-*`) power badges and callouts. Body
text uses the `gray-100…500` scale; 600/800/900 are background/border roles.

`color-scheme` is set per theme, so native selects, date pickers and scrollbars
render in the active theme.

### Fonts

- **Fira Sans** (400/500/600/700) for UI text: `font-sans`.
- **Fira Code** (400/500) for identifiers, paths, IPs and sizes: `font-mono`.
- Both are self-hosted from `@fontsource/*`; the app never requests a font CDN.
  The chart CSP allows `font-src 'self' data:`. Body line-height is 1.5.

### Tailwind color mapping

`ui/tailwind.config.js` maps only the shades the UI actually uses:
`gray` 100–600/800/900, `green` 200/300/400/500/700/800/900, `red`
200–900/950, `yellow` 300/400/500/700/900, `amber` 100/200/300/400/700/800/900/950,
`blue` 300/400/900, `purple` 300/400/900, `emerald` 200/300/700/900. To add a
new shade, add the variable to **both** theme blocks in `app.css` and list it in
the config.

## Shell

- `>= lg` (1024 px): fixed sidebar, persisted expanded/collapsed state
  (`lg:w-64` / `lg:w-16`), content offset by `lg:pl-64` / `lg:pl-16`.
- `< lg`: sticky `h-14` top bar with the hamburger (`aria-label="Open
  navigation"`, `aria-expanded`, `aria-controls="sidebar-nav"`). The sidebar is
  an off-canvas drawer with a backdrop; Escape, backdrop click and navigation
  close it, and focus returns to the hamburger.
- `main#main-content` has `tabindex="-1"`; client-side navigation focuses it.
  A "Skip to main content" link is the first focusable element.
- The sidebar wordmark is **not** a heading. Each page owns exactly one `<h1>`.

### PWA shell

The UI is installable from a browser. The moving parts are deliberately small
and same-origin:

- `ui/static/manifest.webmanifest` declares `Naslos`, `/` as `id`/`start_url`/
  `scope`, `standalone` display and the dark `#0b1120` theme/background. The
  192/512 icons and the 512 maskable icon live under `ui/static/icons/`; the
  180 px Apple touch icon is at the site root.
- `ui/src/app.html` adds the manifest link plus `theme-color` and the Apple
  `apple-mobile-web-app-*` metadata.
- `ui/static/sw.js` is hand-written (no build plugin). It precaches only the
  shell files and caches only same-origin `/_app/immutable/`, icons, manifest,
  logo and font requests. Hashed immutable assets are cache-first, while the
  manifest, icons and logo are network-first with a cached fallback so the
  nginx no-cache revalidation reaches installed clients. It never intercepts
  `/api`, `/authelia`, `/traefik`, `/mcp`, non-GET or cross-origin requests,
  never caches navigation responses, and uses network-first navigation with
  `ui/static/offline.html` only when the network fails.
- Registration happens in `+layout.svelte` on mount and only when
  `import.meta.env.PROD` is set, so the dev server and HMR are unaffected. It is
  best-effort and quiet: the attempt is skipped outside a secure context, a
  rejected registration is a `console.debug` line (never an error or an
  unhandled rejection), and no page shows a console error when it fails. A
  browser refuses to register a worker from an origin whose TLS certificate it
  does not accept (the normal self-signed LAN certificate) and logs its own
  "An SSL certificate error occurred when fetching the script." diagnostic
  before page code sees the rejection, so PWA installability and the offline
  fallback are unavailable on that origin, though the app itself is unaffected.
  `+layout.svelte` publishes an active worker to `$lib/stores/pwa`
  (`serviceWorkerActive`), so the e2e suite can tell "no worker here" apart
  from "the worker is broken".
- `InstallApp.svelte` lives in the sidebar footer next to `ThemeToggle`. The
  **Install app** button renders only once a service worker is active (a prompt
  is meaningless without one) and not in standalone mode; it shows after
  `beforeinstallprompt`, calls `prompt()`, and disappears after `appinstalled`.
  iOS Safari (no `beforeinstallprompt`) gets a short Share → Add to Home Screen
  note instead of a dead button.
- `ui/nginx.conf` serves `sw.js`, the manifest and `offline.html` with explicit
  MIME types and `Cache-Control: no-cache, must-revalidate` so a deploy is
  picked up. `ui/tests/pwa.spec.ts` covers the manifest, icons, service-worker
  type, page metadata, the quiet-failure contract and the install affordance;
  `ui/tests/console.ts` drops Chromium's own untrusted-certificate line from
  the "page logs no console error" assertions, since no page code can suppress
  it.

### z-index scale

| Layer | z-index | Notes |
| --- | --- | --- |
| Sidebar (desktop) | 30 | `z-30` |
| Mobile backdrop / drawer | 40 | `z-40` |
| Modal | 50 | `z-50`, overlay keeps `.fixed.inset-0` |
| Toast | 60 | `z-[60]` |
| Skip link | 70 | only while focused |

## Spacing and shape

- Page padding: `p-4 sm:p-6 lg:p-8`; page header bottom margin `mb-8`.
- Cards: `rounded-xl`, `p-6`, 1px `--n-border`, subtle shadow.
- Buttons/inputs: `rounded-lg`, minimum 40 px high; `.btn-sm` is 36 px.
- Icon-only controls: `.icon-btn` keeps a 40×40 hit area.
- Transitions are 150–250 ms and respect `prefers-reduced-motion`.

## Components

All components use legacy Svelte syntax and typed props. Import paths are under
`$lib/`.

### `PageHeader.svelte`

Props: `title: string`, `subtitle?: string`, `breadcrumbs?: {label: string;
href?: string}[]`. Slots: `actions`. Sets
`<title>{title} · Naslos</title>`. Renders the page's single `<h1>`.

```svelte
<PageHeader title="Pools" subtitle="Monitor and manage your ZFS pools."
  breadcrumbs={[{ label: 'Storage' }, { label: 'Pools' }]}>
  <div slot="actions"><Button variant="secondary">Import Pool</Button></div>
</PageHeader>
```

### `Button.svelte`

Props: `variant?: 'primary' | 'secondary' | 'danger' | 'ghost'` (default
`primary`), `size?: 'sm' | 'md' | 'icon'` (default `md`), `type?: 'button' |
'submit' | 'reset'` (default `button`), `loading?: boolean`, `disabled?:
boolean`, `href?: string`. Forwards `click`. Renders `<a>` when `href` is set.
Extra attributes pass through. While loading it renders a spinner, sets
`aria-busy="true"` and is disabled.

### `FormField.svelte`

Props: `label: string`, `id: string`, `required?: boolean`, `hint?: string`,
`error?: string`. Default slot: the control. The label text is exactly
`{label}` plus ` *` when required (so `getByLabel('Name *')` works). Hint id is
`${id}-hint`; error id is `${id}-error` and carries `role="alert"`. Wire
`aria-describedby` on the control when both are present.

### `DataTable.svelte`

Props: `label?: string` (default `Table`). Default slot. Wraps a real
`<table>` in a horizontal-scroll frame with rounded borders, muted uppercase
headers and hover rows (`.data-table` in `app.css`). The frame is a labelled,
focusable `role="region"` so keyboard users can scroll wide read-only tables;
pass a meaningful `label` (for example `Users`).

### `AsyncState.svelte`

Props: `loading?: boolean`, `error?: string`, `empty?: boolean`,
`loadingText?: string` (default `Loading…`), `emptyTitle?: string`,
`emptyDetail?: string`, `emptyIcon?: string`, `onRetry?: (() => void) | null`.
States are mutually exclusive in this order: loading → error → empty → default
slot. Named slot `emptyAction` renders buttons/links inside the empty state
(for example `Create Your First Pool`). `LoadingState` keeps `data-testid="page-loading"` and renders the exact
string passed.

### `LoadingState.svelte`

Prop: `label?: string` (default `Loading…`). `role="status"`,
`aria-busy="true"`, `data-testid="page-loading"`.

### `ErrorState.svelte`

Props: `message?: string`, `retry?: (() => void) | null`. `role="alert"` and a
Retry button when `retry` is set.

### `EmptyState.svelte`

Props: `icon?: string`, `title?: string`, `detail?: string`. Slots: `action`
(preferred) or default. The card copy is caller-owned.

### `Skeleton.svelte`

Props: `width?: string` (default `w-full`), `height?: string` (`h-4`),
`rounded?: string` (`rounded-md`), `label?: string`. The pulse collapses under
`prefers-reduced-motion`.

### `Modal.svelte`

Props: `open?: boolean` (default `true`), `title: string`, `onClose: () =>
void`, `size?: 'sm' | 'md' | 'lg' | 'xl'`, `wide?: boolean` (legacy alias for
`size="lg"`). Slots: default body, `footer` (right-aligned; full-width stacked
below `sm`). The overlay keeps `.fixed.inset-0` and `z-50`. `use:modal` applies
`role="dialog"`, `aria-modal`, `aria-labelledby` from the title, focus trapping,
Escape, focus restoration, body scroll lock and `inert` on the background.
Below `sm` the dialog is a full-screen sheet.

### `ConfirmDialog.svelte` + `$lib/stores/confirm`

`confirmAction(options): Promise<boolean>` replaces `window.confirm()`.
Options: `title`, `message`, `confirmLabel?`, `cancelLabel?`, `tone?: 'danger' |
'primary'`, `typedConfirmation?: string`. With `typedConfirmation`, the confirm
button stays disabled until the exact text is typed. `ConfirmDialog` is mounted
once in `+layout.svelte`; pages only await the promise. Store exports:
`confirmAction`, `resolveConfirm`, `confirmState`, types `ConfirmOptions`,
`ConfirmRequest`, `ConfirmTone`.

```svelte
if (!(await confirmAction({
  title: 'Delete share',
  message: `Delete “${name}”? The dataset is kept.`,
  tone: 'danger'
}))) return;
```

### `Toast.svelte`

Renders `$appToasts` from `$lib/stores/appJobs`. Informational toasts use
`role="status"`, error toasts `role="alert"`. Width is
`min(20rem, calc(100vw - 2rem))`.

### `AppJobsDrawer.svelte`

The app jobs drawer shows a role `progressbar` with an indeterminate animation.
The API exposes no numeric percentage, so **never** add `aria-valuenow` or a
fake width.

### `StatusBadge.svelte`

Props: `state?: string`, `label?: string`, `tone?: 'ok' | 'warn' | 'bad' |
'info' | 'neutral' | ''`, `unknownTone?: Tone`. The state → tone table is in
`$lib/status.ts` (`toneFor(value, fallback)`), the single mapping. Use it for
non-badge surfaces too.

### `Icon.svelte`

Props: `name: string`, `size?: number` (20), `label?: string`. Icons are
inline Lucide-style paths; use `label` only when the icon conveys information
without adjacent text. No emoji icons.

## Helpers and stores

| Module | Exports |
| --- | --- |
| `$lib/api.ts` | `api<T>(path, init?): Promise<T>`, `ApiError { status, message }`. Throws `ApiError` for non-2xx, decodes JSON, supports `signal`. |
| `$lib/format.ts` | `formatBytes`, `formatBytesPerSec`, `formatMillicores`, `formatUsage`, `fmtTime(ts)`, `fmtRelative(ts)` |
| `$lib/status.ts` | `Tone`, `toneFor(value, fallback?)` |
| `$lib/stores/sidebar.ts` | `sidebarCollapsed`, `toggleSidebar`, `mobileNavOpen`, `openMobileNav`, `closeMobileNav`, `toggleMobileNav` |
| `$lib/stores/confirm.ts` | `confirmAction`, `resolveConfirm`, `confirmState` |
| `$lib/stores/systemUpdates.ts` | `systemUpdates`, `refreshSystemUpdates()`, `SystemUpdates` |
| `$lib/actions/modal.ts` | `modal` action, `lockBodyScroll`, `unlockBodyScroll` |
| `$lib/actions/drawer.ts` | `mobileDrawer` action (mobile navigation focus trap) |

### Files browser

`ui/src/routes/files/+page.svelte` composes the shared components for the file
browser (`FR-FILE-15`): grouped-button sections (**Files**, **Trash**,
**My links**), a dataset `<select>`, a labelled folder breadcrumb `<nav>`,
`DataTable` for the table view and a `role="list"` grid for the grid view.
Checkbox selection is explicit (no `aria-selected` on table rows), the header
checkbox uses `indeterminate`, and arrow keys/Space/Enter/Escape work on the
entry buttons while native checkboxes keep Space toggling selection. HTML and
SVG files never open an inline preview; the preview dialog offers Download for
them. Uploads show real byte progress in `role="progressbar"` with
`aria-valuenow` from `ui/src/lib/files/uploadQueue.ts` (never fake progress),
and the queue supports Pause/Resume/Cancel/Retry/Dismiss/Overwrite plus a
reload-safe interrupted state that asks the user to reselect the file.

The API client for `/api/files/*` and `/api/share-links/*` is isolated in
`ui/src/lib/files/api.ts` (types, route helpers, preview safety helpers,
`entryIcon`) so path/payload alignment with the backend stays in one module.
Share-link creation shows the one-time URL in a labelled card and warns that
it will not be shown again. One-time URL `code` blocks and progress bars both
pass the axe scans in dark and light themes.

### Search and Ask

`ui/src/routes/search/+page.svelte` uses `PageHeader`, `FormField`, `Button`,
`StatusBadge`, `EmptyState`, `ErrorState` and `LoadingState` for the `/search`
page; its request/SSE client is isolated in `ui/src/lib/search/api.ts`. The
page offers a dataset `<select>` (single or **All readable datasets**), a
labelled query form, result cards (file link, kind and Cloud/Local badges,
snippet, **Open in Files**) and **Load more** pagination. Notices from the API
use `.callout-warn` with `role="status"`; errors use `role="alert"` and the
shared retry state.

The **Ask** panel is a real form with a labelled textarea; it is disabled with
an explicit reason when no single dataset/answer model is available; it maps
`askUnavailableReason`/`askConsentRequired` to a consent, disabled-indexing,
disabled-provider or missing-answer-model explanation. Answers
stream through the `meta`/`delta`/`done`/`error` SSE events into browser-only
conversation turns with citation lists. Prior history is clamped client-side
to the server limits (4000 characters per message, 20 000 total, 10 turns), and
pagination stops at the API offset cap (400) with a refine-your-search note.
Changing the dataset aborts/invalidates in-flight requests and disables the
selector while an Ask stream is active. Every model- or file-derived string
(question, answer, snippet, citation text) is rendered as Svelte text — never
`{@html}` — so injected HTML, `<script>`, remote `<img>` and external links
stay literal text. The only anchors are Naslos-built `/files?dataset=…&path=…`
links from real hits/citations. The suite checks keyboard submission, a 390 px
mobile viewport (no horizontal overflow), and axe-clean dark and light themes
in `ui/tests/search.spec.ts`. Files and Datasets headers link to `/search`.
In the admin AI settings dialog, enabling a cloud embedding or cloud answer
provider shows a dedicated cloud-consent note/checkbox; local embeddings with a
cloud answer provider require the answer-provider consent wording.

## State patterns

1. Load with `loading = true`, clear the previous error, `await api(...)`, then
   render data.
2. Render `<AsyncState loading={loading} error={error} empty={items.length === 0}
   loadingText="Loading users..." onRetry={load}>` around the real content.
   Retries set `loading = true` again so the empty state never flashes.
   Background polls and refreshes must not blank loaded data: pass
   `error={hasData ? '' : error}` and show later failures as an inline
   `.callout-bad` (`role="alert"`) above the last good content.
3. Report mutations with a Toast. Do not use `alert()`.
4. Confirm destructive actions with `confirmAction()`; do not use
   `window.confirm()`. Use `typedConfirmation` for irreversible deletes when
   the name matters.
5. Keep background jobs in the existing job stores; never fake progress.

## Forms

- Every control has a visible `<label>` bound with `for`/`id`; no
  placeholder-only labels.
- Use a real `<form on:submit|preventDefault={submit}>` and a submit button
  (`type="submit"`) so Enter works and password managers recognize the form.
- Wrap controls in `FormField`; required fields get `required` and the browser's
  native validation where appropriate. Show server errors in the field's
  `error` prop and in a page-level `role="alert"` for non-field failures.
- Mark buttons that only close a dialog as `type="button"`.

## Tables

- Use `DataTable` with a real `<table>`, `<thead>`, `<tbody>` and `<th
  scope="col">`.
- Numbers and sizes are right-aligned and use `font-mono`; status columns use
  `StatusBadge`.
- Empty results render `EmptyState` (or `AsyncState empty`), not a bare header
  row.

## Breakpoints

Tailwind defaults: `sm` 640, `md` 768, `lg` 1024, `xl` 1280, `2xl` 1536.
The shell switches at `lg`; dialogs switch from sheet to centered at `sm`;
cards commonly go 1 → 2 → 3 columns at `sm`/`lg`.

## Accessibility checklist

- One `<h1>` per route; headings descend without skipping levels.
- Skip link is first; `main#main-content` is the focus target after navigation.
- All interactive elements show the 2px accent `:focus-visible` outline.
- Icon-only buttons have `aria-label`; the hamburger also sets
  `aria-expanded`/`aria-controls`.
- Dialogs trap focus, close on Escape, restore focus, lock body scroll and
  inert the background. Nested dialogs close top-down.
- `aria-current="page"` marks the active route; the active style is not
  color-only (left accent bar).
- Errors use `role="alert"`; loading uses `role="status"` + `aria-busy`.
- Text meets 4.5:1 and non-text controls 3:1 in both themes; status is never
  conveyed by color alone.
- Motion respects `prefers-reduced-motion`; transitions stay 150–250 ms.
