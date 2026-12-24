# Desktop frontend

The desktop uses TypeScript and Vite, wrapped by the native Tauri host in
`src-tauri`. Planning, measurement, profile persistence, report operations, and
capability checks all go through Rust commands. A plain browser can still render
the interface, but it reports that the native runtime is unavailable and does not
simulate a successful result.

## Source layout

- `src/main.ts` mounts the page and wires the modules together.
- `src/tokens.css` defines the design tokens (type, space, colour roles for light
  and dark) and loads the bundled Atkinson Hyperlegible fonts from `src/fonts/`.
  The planner uses a byte-identical copy in `site/`; edit both together.
  `src/style.css` builds every component from these tokens. Amber marks only
  what sends network traffic, red only changes, deletion and failure.
- `src-tauri/icons/` holds the app icons; the SVG masters are in `docs/brand/`.
- `src/markup.ts` holds the static page structure. Element ids are a contract with
  the scripts that bind to them.
- `src/state.ts` is the single view-state object, including the generation
  counters that discard stale responses.
- `src/model.ts` (requests, fingerprints, run summaries), `src/render.ts`
  (escaped markup fragments) and `src/evidence.ts` (tables for recorded
  measurements) are pure. Report values can come from the network, so
  `evidence.ts` passes every one through `escape()`.
- `src/plan.ts`, `run.ts`, `profiles.ts`, `reports.ts`, `runtime.ts`,
  `navigation.ts`, `measurement.ts` and `library.ts` each own one view concern.
- `src/bridge.ts` is the only module that calls Tauri. Keep its location and its `native` and `command` exports.

## Commands

From this directory:

```sh
npm ci
npm run check
npm run build
```

`npm run dev` serves the interface at `http://127.0.0.1:1420`.

The production frontend excludes the WebdriverIO plugin; `scripts/check-production.mjs`
fails the build if instrumentation reaches a production asset.

The seven flows share one review-then-start lifecycle. Changing a field, output
path, workflow, or loaded profile invalidates the preview. A single active run
stays visible across flows, progress polling runs at four non-overlapping polls
per second, and cancellation targets the active run identifier. Recent activity
is capped at 64 entries. Reports load in pages of at most 20 rows, with missing
metrics shown as unavailable. Path, throughput and flat legacy records appear as
tables; the JSON below them always holds the complete records.

Profile and result path fields are passed to Rust, so use explicit absolute paths
when the launch working directory is uncertain. After loading a profile, review
the resolved plan: its JSON settings form the final override layer. Platform
capabilities and helper limitations appear as the runtime reports them.
