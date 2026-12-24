import { escape as e, type Json } from './model';

// Turns recorded measurements into tables. Pure: it only shows what a record contains, says when a value is missing,
// and never judges a hop, because loss at a middle hop is often just a router limiting its replies.
// Host names, addresses and errors come from the network, so every value is escaped here, and a record gets a table only
// when its fields have the shape Rust writes. Anything else is left to the JSON, so no failure can go unseen.

const object = (value: unknown): Json | null => (value && typeof value === 'object' && !Array.isArray(value) ? value as Json : null);
const objects = (value: unknown): Json[] => (Array.isArray(value) ? value.map(object).filter((item): item is Json => item !== null) : []);
const texts = (value: unknown): string[] => (Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string' && item !== '') : []);
const amount = (value: unknown): number | null => (typeof value === 'number' && Number.isFinite(value) ? value : null);
const text = (value: unknown): string | null => (typeof value === 'string' && value !== '' ? value : null);

// Tables only look up names they know; a record cannot reach inherited properties.
const lookup = (names: Record<string, string>, key: unknown): string | undefined => (
  typeof key === 'string' && Object.hasOwn(names, key) ? names[key] : undefined
);

function failure(error: unknown): string {
  if (typeof error === 'string' && error) return error;
  const message = text(object(error)?.message);
  const category = text(object(error)?.category);
  return message ? `${category ? `${category}: ` : ''}${message}` : 'Unreadable error. See the JSON below.';
}

const missing = (label = 'Unavailable') => `<span class="missing">${e(label)}</span>`;
const shown = (value: string | null, label?: string) => (value === null ? missing(label) : e(value));

function count(value: number): string {
  return value.toLocaleString('en-US');
}

function decimal(value: unknown): string | null {
  const number = amount(value);
  if (number === null) return null;
  // A small measured value must not read as zero.
  if (number > 0 && number < 0.005) return '< 0.01';
  return number.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
}

function percent(value: unknown): string | null {
  const number = amount(value);
  if (number === null) return null;
  if (number > 0 && number < 0.005) return '< 0.01';
  if (number < 100 && number >= 99.995) return '> 99.99';
  return number.toLocaleString('en-US', { maximumFractionDigits: 2 });
}

function words(value: unknown): string | null {
  const name = text(value)?.replaceAll('_', ' ');
  return name ? name.charAt(0).toUpperCase() + name.slice(1) : null;
}

type Column = [label: string, figure?: boolean];

function table(label: string, columns: Column[], rows: string[]): string {
  const head = columns.map(([name, figure]) => `<th scope="col"${figure ? ' class="figure"' : ''}>${e(name)}</th>`);
  return `<div class="table-scroll" tabindex="0" role="region" aria-label="${e(label)}"><table class="ledger">`
    + `<thead><tr>${head.join('')}</tr></thead><tbody>${rows.join('')}</tbody></table></div>`;
}

const cell = (html: string, figure = false) => `<td${figure ? ' class="figure"' : ''}>${html}</td>`;
const notice = (message: string, alert = false) => `<p class="notice"${alert ? ' data-tone="alert"' : ''}>${e(message)}</p>`;

function facts(entries: [label: string, html: string][]): string {
  return `<dl class="facts">${entries.map(([label, html]) => `<div class="fact"><dt>${e(label)}</dt><dd>${html}</dd></div>`).join('')}</dl>`;
}

function section(title: string, body: string): string {
  return `<section class="evidence"><h4>${e(title)}</h4>${body}</section>`;
}

function status(value: unknown): string {
  const label = words(value);
  return label ? `<span class="status" data-status="${e(label)}">${e(label)}</span>` : missing();
}

// Best to worst on a scale shared by all hops of the table; the mark is the average.
function range(statistics: Json, scale: number): string {
  const [best, average, worst] = [statistics.best_ms, statistics.average_ms, statistics.worst_ms].map(amount);
  if (best == null || average == null || worst == null || scale <= 0) return missing();
  const at = (value: number) => `${Math.min(100, Math.max(0, (value / scale) * 100)).toFixed(2)}%`;
  return `<span class="range" aria-hidden="true" style="--best:${at(best)};--average:${at(average)};--worst:${at(worst)}"></span>`;
}

function hopTable(label: string, hops: Json[]): string {
  const named = hops.some(hop => text(hop.hostname));
  const numbered = hops.some(hop => text(hop.asn));
  const scale = hops.reduce((highest, hop) => Math.max(highest, amount(object(hop.statistics)?.worst_ms) ?? 0), 0);
  const columns: Column[] = [
    ['TTL', true], ['Address'], ...(named ? [['Hostname'] as Column] : []), ...(numbered ? [['AS'] as Column] : []),
    ['Loss %', true], ['Sent', true], ['Average ms', true], ['Best ms', true], ['Worst ms', true], ['Std dev ms', true],
    [scale > 0 ? `Range, 0 to ${decimal(scale)} ms` : 'Range'],
  ];
  const rows = hops.map(hop => {
    const statistics = object(hop.statistics) ?? {};
    const others = objects(hop.responders).length - 1;
    const address = shown(text(hop.address), 'No reply') + (others > 0 ? ` <span class="missing">and ${count(others)} more</span>` : '');
    const sent = amount(statistics.sent);
    const cancelled = amount(statistics.cancelled) ?? 0;
    // Rust writes 0 % when every probe was cancelled; nothing was measured then.
    const loss = sent !== null && sent - cancelled <= 0 ? null : percent(statistics.loss_percent);
    const times = amount(statistics.received) === 0
      ? `<td colspan="5">${missing()}</td>`
      : [statistics.average_ms, statistics.best_ms, statistics.worst_ms, statistics.stddev_ms]
        .map(value => cell(shown(decimal(value)), true)).join('') + cell(range(statistics, scale));
    return '<tr>' + cell(shown(amount(hop.ttl) === null ? null : String(hop.ttl)), true) + cell(`<span class="data address">${address}</span>`)
      + (named ? cell(`<span class="data hostname">${shown(text(hop.hostname))}</span>`) : '')
      + (numbered ? cell(shown(text(hop.asn))) : '')
      + cell(loss !== null && loss !== '0' ? `<strong>${e(loss)}</strong>` : shown(loss), true)
      + cell(shown(sent === null ? null : count(sent)) + (cancelled > 0 ? ` <span class="missing">${count(cancelled)} cancelled</span>` : ''), true) + times + '</tr>';
  });
  return table(label, columns, rows);
}

function traceEvidence(record: Json, index: number): string {
  const hops = objects(record.hops);
  const [done, planned] = [amount(record.completed_cycles), amount(record.planned_cycles)];
  const host = text(record.host) ?? 'unknown host';
  return section(`Measurement ${count(index)}: path trace to ${host}`, facts([
    ['Address', shown(text(record.target))],
    ['Probe type', shown(text(record.probe_type))],
    ['Round', shown(text(record.round))],
    ['Cycles', shown(done === null || planned === null ? null : `${count(done)} of ${count(planned)}`)],
    ['Status', status(record.status)],
  ]) + (hops.length ? hopTable(`Hops to ${host}`, hops) : notice('No hops recorded.'))
    + (hops.some(hop => objects(hop.mpls).length) ? notice('MPLS labels were recorded. They are in the JSON below.') : '')
    + texts(record.errors).map(error => notice(error, true)).join(''));
}

const sampleWords: Record<string, string> = { timeout: 'No reply', cancelled: 'Cancelled', unreachable: 'Unreachable' };

function sampleLabel(sample: Json): string {
  const time = decimal(sample.elapsed_ms);
  const word = lookup(sampleWords, sample.status);
  return [time, word].filter(Boolean).join(' ') || 'Unavailable';
}

function sampleTable(label: string, hops: Json[]): string {
  return table(label, [['TTL', true], ['Address'], ['Samples ms'], ['Destination']], hops.map(hop => '<tr>'
    + cell(shown(amount(hop.ttl) === null ? null : String(hop.ttl)), true)
    + cell(`<span class="data address">${shown(text(hop.address), 'No reply')}</span>`)
    + cell(`<span class="data">${shown(objects(hop.samples).map(sampleLabel).join(', ') || null)}</span>`)
    + cell(hop.reached_destination === true ? 'Reached' : hop.reached_destination === false ? 'Not reached' : missing()) + '</tr>'));
}

function basicEvidence(record: Json, index: number): string {
  const host = text(record.host) ?? 'unknown host';
  const ping = objects(record.ping);
  const replies = ping.filter(sample => sample.status === 'reply').length;
  const cancelled = ping.filter(sample => sample.status === 'cancelled').length;
  const failed = texts(record.failed_stages);
  const statistics = objects(record.path_statistics);
  const trace = objects(record.trace);
  const port = amount(record.tcp_port) ?? 443;
  // A TCP check that never ran or was cancelled is recorded as false too; only a listed failure of a run that was not
  // cancelled means the port did not answer.
  const refused = failed.includes(`Tcp${port}`) && record.status !== 'cancelled';
  const tcp = record.tcp_443_ok === true ? 'Connected' : refused ? 'Not connected' : null;
  const hops = statistics.length
    ? hopTable(`Hops to ${host}`, statistics)
    : trace.length ? sampleTable(`Hops to ${host}`, trace) : notice('No hops recorded.');
  return section(`Measurement ${count(index)}: path checks to ${host}`, facts([
    ['Address', shown(text(record.target))],
    ['Round', shown(text(record.round))],
    ['Ping', shown(ping.length ? `${replies} of ${ping.length} replied${cancelled ? `, ${cancelled} cancelled` : ''}` : null)],
    [`TCP port ${port}`, shown(tcp)],
    ['Failed stages', failed.length ? e(failed.join(', ')) : 'None'],
    ['Status', status(record.status)],
  ]) + hops + objects(record.stage_errors)
    .map(error => notice([text(error.stage), text(error.message)].filter(Boolean).join(': ') || 'Unknown stage error', true)).join(''));
}

const directions: Record<string, string> = { tx: 'transmit', rx: 'receive', bidirectional: 'both ways' };

function load(spec: Json): string | null {
  if (spec.protocol === 'udp') {
    const rate = amount(spec.udp_rate_bps);
    return rate === null ? null : `${(rate / 1e6).toLocaleString('en-US', { maximumFractionDigits: 3 })} Mbit/s`;
  }
  const bytes = amount(spec.tcp_window_bytes);
  if (bytes === null) return 'Default';
  return bytes % 1024 === 0 ? `${count(bytes / 1024)} KiB` : `${count(bytes)} bytes`;
}

interface Indexed { record: Json; index: number }

function throughputEvidence(items: Indexed[]): string {
  const target = (record: Json) => text((object(object(record.result)?.spec) ?? object(record.spec))?.target);
  const targets = [...new Set(items.map(item => target(item.record)).filter((name): name is string => name !== null))];
  const gaps = new Map<string, number[]>();
  const breached: string[] = [];
  const rows = items.map(({ record, index }) => {
    const result = object(record.result);
    const spec = object(result?.spec) ?? object(record.spec) ?? {};
    const udp = spec.protocol === 'udp';
    const kind = [text(spec.protocol)?.toUpperCase(), lookup(directions, spec.direction)].filter(Boolean).join(' ');
    const streams = amount(spec.streams);
    const breaches = texts(record.threshold_breaches);
    // Breaches stand below the table, where a narrow window cannot cut them off; the red test number points to them.
    for (const breach of new Set(breaches)) breached.push(notice(`Test ${count(index)}: ${breach}`, true));
    const start = '<tr>' + `<td class="figure${breaches.length ? ' failure' : ''}">${count(index)}</td>` + cell(`<span class="kind">${shown(kind || null)}</span>`) + cell(shown(text(spec.dscp)))
      + cell(shown(streams === null ? null : count(streams)), true) + cell(shown(load(spec)), true);
    if (!result) return `${start}<td colspan="5" class="failure">${e(failure(record.error))}</td></tr>`;
    for (const gap of new Set(texts(result.unavailable_metrics))) {
      if (!gaps.has(gap)) gaps.set(gap, []);
      gaps.get(gap)!.push(index);
    }
    const retransmits = amount(result.retransmits);
    return start + cell(shown(decimal(result.tx_mbps)), true) + cell(shown(decimal(result.rx_mbps)), true)
      + cell(shown(percent(result.loss_pct), udp ? undefined : 'Not measured'), true)
      + cell(shown(decimal(result.jitter_ms), udp ? undefined : 'Not measured'), true)
      + cell(shown(retransmits === null ? null : count(retransmits), udp ? 'Not measured' : undefined), true) + '</tr>';
  });
  const title = targets.length === 1 ? `Throughput against ${targets[0]}` : 'Throughput';
  return section(title, table(title, [
    ['Test', true], ['Type'], ['DSCP'], ['Streams', true], ['Window or rate', true], ['TX Mbit/s', true], ['RX Mbit/s', true],
    ['Loss %', true], ['Jitter ms', true], ['Retransmits', true],
  ], rows) + (breached.join('') || notice('No threshold breaches recorded.')) + [...gaps].map(([gap, tests]) => notice(`${tests.length === 1 ? 'Test' : 'Tests'} ${tests.join(', ')}: ${gap}`)).join(''));
}

const flatColumnLimit = 24;
const flatTextLimit = 300;

// Legacy and CSV records are plain name and value lists.
function isFlat(record: Json): boolean {
  const values = Object.values(record);
  return values.length > 0 && values.length <= flatColumnLimit && values.every(value => (
    value === null || typeof value === 'number' || typeof value === 'boolean' || (Array.isArray(value) && value.length === 0)
    || (typeof value === 'string' && value.length <= flatTextLimit)
  ));
}

function flatEvidence(items: Indexed[]): string {
  const names = Object.keys(items[0]!.record);
  return section('Recorded values', table('Recorded values', names.map((name): Column => [name]), items.map(({ record }) => (
    `<tr>${names.map(name => {
      const value = record[name];
      return cell(value === null || value === '' ? missing() : Array.isArray(value) ? missing('Empty') : e(value));
    }).join('')}</tr>`
  ))));
}

// A TTL has 255 values; the other lists are bounded so that a crafted record cannot freeze the window.
const hopLimit = 255;
const listLimit = 1000;

const every = (value: unknown, limit: number, test: (item: unknown) => boolean): boolean => (
  Array.isArray(value) && value.length <= limit && value.every(test)
);
const isText = (value: unknown) => typeof value === 'string';
const isObject = (value: unknown) => object(value) !== null;
const areHops = (value: unknown) => every(value, hopLimit, hop => (
  isObject(hop) && (!('samples' in (hop as Json)) || every((hop as Json).samples, listLimit, isObject))
));

type Kind = 'trace' | 'basic' | 'throughput' | 'failed' | 'flat' | 'other';

function kindOf(record: Json): Kind {
  const failed = 'error' in record;
  if ('hops' in record) {
    return !failed && 'probe_type' in record && areHops(record.hops) && every(record.errors, listLimit, isText) ? 'trace' : 'other';
  }
  if ('ping' in record || 'trace' in record) {
    return !failed && every(record.ping, listLimit, isObject) && areHops(record.trace)
      && (record.path_statistics === null || areHops(record.path_statistics))
      && every(record.failed_stages, listLimit, isText) && every(record.stage_errors, listLimit, isObject) ? 'basic' : 'other';
  }
  const result = object(record.result);
  if (result) {
    return !failed && object(result.spec) && every(record.threshold_breaches, listLimit, isText)
      && every(result.unavailable_metrics, listLimit, isText) ? 'throughput' : 'other';
  }
  if (object(record.spec) && failed) return 'throughput';
  if ('error' in record && (object(record.item) || typeof record.measurement === 'number' || Object.keys(record).length === 1)) return 'failed';
  return isFlat(record) ? 'flat' : 'other';
}

function failedEvidence(record: Json, index: number): string {
  const host = text(object(record.item)?.host);
  return notice(`Measurement ${count(index)}${host ? `, ${host}` : ''}: ${failure(record.error)}`, true);
}

// Rust wraps each record as { schema_version, provenance, measurement }; legacy reports hold it directly.
function unwrap(row: unknown): Json | null {
  const envelope = object(row);
  const record = object(envelope?.measurement);
  if (!envelope || !record) return envelope;
  const expected = Object.keys(envelope).every(key => ['schema_version', 'provenance', 'measurement'].includes(key));
  return expected ? record : null;
}

// `offset` is the position of the first row in the whole report. `omitted` counts the rows that only the JSON shows.
export function evidence(rows: unknown[], offset: number): { html: string; omitted: number } {
  const parts: string[] = [];
  let omitted = 0;
  let group: { key: string; kind: Kind; items: Indexed[] } | null = null;
  const flush = () => {
    if (group) parts.push(group.kind === 'throughput' ? throughputEvidence(group.items) : flatEvidence(group.items));
    group = null;
  };
  rows.forEach((row, position) => {
    const index = offset + position + 1;
    const record = unwrap(row);
    const kind = record ? kindOf(record) : 'other';
    if (record && (kind === 'throughput' || kind === 'flat')) {
      // Neighbouring records of the same shape share one table.
      const key = kind === 'flat' ? JSON.stringify(Object.keys(record)) : kind;
      if (group?.key !== key) flush();
      group ??= { key, kind, items: [] };
      group.items.push({ record, index });
      return;
    }
    flush();
    if (record && kind === 'trace') parts.push(traceEvidence(record, index));
    else if (record && kind === 'basic') parts.push(basicEvidence(record, index));
    else if (record && kind === 'failed') parts.push(failedEvidence(record, index));
    else omitted++;
  });
  flush();
  if (!rows.length) parts.push(notice('This report has no measurements.'));
  if (omitted) parts.push(notice(`${omitted === 1 ? '1 record has' : `${count(omitted)} records have`} no table view. The JSON below shows everything.`));
  return { html: parts.join(''), omitted };
}

function change(value: unknown): string | null {
  const number = amount(value);
  if (number === null) return null;
  return number === 0 ? 'No difference' : `${number > 0 ? '+' : '−'}${count(Math.abs(number))}`;
}

// Shows the comparison as Rust reports it; the desktop calculates no differences of its own.
export function comparisonSummary(data: Json): string {
  const seconds = (value: unknown) => { const shownValue = decimal(value); return shownValue === null ? null : `${shownValue} s`; };
  const pair = (label: string, baseline: string | null, current: string | null) => (
    `<tr><th scope="row">${e(label)}</th>${cell(shown(baseline))}${cell(shown(current))}</tr>`
  );
  return table('Comparison with baseline', [['Value'], ['Baseline'], ['This report']], [
    pair('Recorded', text(data.baseline_timestamp), text(data.current_timestamp)),
    pair('Status', words(data.baseline_status), words(data.current_status)),
    pair('Elapsed', seconds(data.baseline_elapsed), seconds(data.current_elapsed)),
  ]) + facts([
    ['Measurements against baseline', shown(change(data.total_delta))],
    ['Failed against baseline', shown(change(data.failed_delta))],
  ]);
}
