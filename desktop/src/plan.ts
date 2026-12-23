import { command } from './bridge';
import { $, control } from './dom';
import { currentRequest, invalidatePreview, setStage, syncPathOptions, updateAvailability } from './measurement';
import { active, errorMessage, fingerprint, type Json, type Request } from './model';
import { planSummary } from './render';
import { pollRun } from './run';
import { state } from './state';

async function reviewPlan(event: Event) {
  event.preventDefault();
  const token = ++state.generation;
  state.planning = true;
  setStage('planning');
  $('plan-error').textContent = '';
  $('plan-state').textContent = 'Resolving and validating the plan…';
  updateAvailability();
  try {
    const request = currentRequest();
    const key = fingerprint(request, control('out').value);
    const result = await command<Json>('plan', { request });
    if (token !== state.generation) return;
    const reviewed = (result.resolved_request as unknown as Request | undefined) ?? request;
    // Pin the reviewed operation so the runtime refuses to start a plan that changed since review.
    const hash = (result.authorization as { reviewed_operation_hash?: unknown } | undefined)?.reviewed_operation_hash;
    state.previewRequest = typeof hash === 'string' ? { ...reviewed, expected_operation_hash: hash } : reviewed;
    state.previewKey = key;
    setStage('ready');
    $('plan-state').textContent = 'Plan ready. Review the resolved settings before starting.';
    $('plan-json').textContent = JSON.stringify(result, null, 2);
    $('plan-details').hidden = false;
    $('plan-summary').innerHTML = planSummary(result);
  } catch (error) {
    if (token === state.generation) {
      state.previewKey = '';
      state.previewRequest = null;
      setStage('error');
      $('plan-error').textContent = errorMessage(error);
      $('plan-state').textContent = 'Plan unavailable. Resolve the issue and review again.';
    }
  } finally {
    state.planning = false;
    updateAvailability();
  }
}

async function startRun() {
  const stale = !state.previewRequest || !state.previewKey || state.previewKey !== fingerprint(currentRequest(), control('out').value);
  if (stale || active(state.run) || state.starting || state.helperBusy) return;
  state.starting = true;
  updateAvailability();
  $('plan-error').textContent = '';
  try {
    await command('start_run', { request: state.previewRequest, out: control('out').value });
    invalidatePreview();
    $('plan-state').textContent = 'Run started. Review a fresh plan before starting another.';
    await pollRun();
  } catch (error) {
    $('plan-error').textContent = errorMessage(error);
  } finally {
    state.starting = false;
    updateAvailability();
  }
}

export function setupPlan() {
  const settingsChanged = () => {
    invalidatePreview();
    updateAvailability();
  };
  $('engine').addEventListener('change', syncPathOptions);
  $('family').addEventListener('change', syncPathOptions);
  $('configuration').addEventListener('input', settingsChanged);
  $('configuration').addEventListener('change', settingsChanged);
  $('configuration').addEventListener('submit', event => void reviewPlan(event));
  $('start').addEventListener('click', () => void startRun());
}
