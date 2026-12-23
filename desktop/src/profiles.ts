import { command } from './bridge';
import { $, control } from './dom';
import { beginTask, invalidateStatus } from './library';
import { currentRequest } from './measurement';
import { errorMessage, parseParameters, profileDestination, type Flow, type Json, type Request } from './model';
import { profileList } from './render';
import { state } from './state';

interface ProfileKey {
  store: string;
  name: string;
}

// A write awaiting confirmation, bound to the editor revision it was requested from.
interface ConfirmTarget extends ProfileKey {
  revision: number;
}

const profiles = {
  // Incremented per list request and store edit so only the latest list is shown.
  generation: 0,
  // Incremented whenever the editor draft changes so pending reads and saves cannot overwrite it.
  revision: 0,
  loading: false,
  mutationBusy: false,
  deleteTarget: null as ConfirmTarget | null,
  overwriteTarget: null as ConfirmTarget | null,
  // The stored profile shown in the editor; saving back to it needs no confirmation.
  loaded: null as ProfileKey | null,
  // A captured workflow request awaiting its first save; Rust resolves it into reusable parameters.
  pendingRequest: null as Request | null,
};

const saveButton = () => $<HTMLFormElement>('profile-form').querySelector<HTMLButtonElement>('button[type="submit"]')!;

function updateProfileControls() {
  const locked = profiles.mutationBusy || profiles.loading;
  saveButton().disabled = locked;
  control('delete-profile').disabled = locked;
  control('confirm-delete').disabled = locked;
  control('confirm-overwrite').disabled = locked;
  control('use-profile').disabled = profiles.loading;
}

export function invalidateProfileEditor() {
  profiles.revision++;
  profiles.loading = false;
  profiles.deleteTarget = null;
  profiles.overwriteTarget = null;
  $('delete-confirm').hidden = true;
  $('overwrite-confirm').hidden = true;
  updateProfileControls();
}

function showProfileParameters(data: Json) {
  profiles.pendingRequest = null;
  $<HTMLTextAreaElement>('profile-json').readOnly = false;
  $('profile-json-label').textContent = 'Parameters (JSON object)';
  control('profile-json').value = JSON.stringify(data, null, 2);
}

// Leaving Profiles drops an unsaved captured request, so the editor does not stay read-only.
export function discardPendingSave() {
  if (profiles.pendingRequest) showProfileParameters({});
}

// Marks the list entry shown in the editor; survives list refreshes after save or delete.
function markLoadedProfile(name: string) {
  document.querySelectorAll<HTMLButtonElement>('[data-profile]').forEach(button => {
    button.setAttribute('aria-current', String(button.dataset.profile === name));
  });
}

function editorIsCurrent(revision: number, navigation: number, store: string) {
  return () => revision === profiles.revision && navigation === state.libraryRevision && store === control('store').value;
}

export async function loadProfiles(announce = true) {
  const token = ++profiles.generation;
  const navigation = state.libraryRevision;
  const store = control('store').value;
  const current = () => token === profiles.generation && navigation === state.libraryRevision && store === control('store').value;
  const task = announce ? beginTask('profiles-status', current) : null;
  try {
    const names = await command<string[]>('profiles_list', { store });
    if (!current()) return;
    $('profile-list').innerHTML = profileList(names);
    if (control('profile-name').value) markLoadedProfile(control('profile-name').value);
    task?.message(names.length ? `${names.length} saved profiles` : 'No profiles in this store. Save a configuration to get started.');
  } catch (error) {
    task?.message(errorMessage(error));
  }
}

async function readProfile(name: string) {
  invalidateProfileEditor();
  const store = control('store').value;
  const current = editorIsCurrent(profiles.revision, state.libraryRevision, store);
  profiles.loading = true;
  updateProfileControls();
  const task = beginTask('profiles-status', current);
  await task.run(async () => {
    const data = await command<Json>('profiles_get', { store, name });
    if (!task.current()) return;
    control('profile-name').value = name;
    profiles.loaded = { store, name };
    showProfileParameters(data);
    markLoadedProfile(name);
    task.message('Profile loaded for review.');
  });
  if (task.current()) {
    profiles.loading = false;
    updateProfileControls();
  }
}

async function saveProfile(overwrite = false) {
  if (profiles.mutationBusy || profiles.loading) return;
  const store = control('store').value;
  const name = control('profile-name').value;
  const request = profiles.pendingRequest;
  const navigation = state.libraryRevision;
  const current = editorIsCurrent(profiles.revision, navigation, store);
  const revision = profiles.revision;
  const task = beginTask('profiles-status', current);
  profiles.overwriteTarget = null;
  $('overwrite-confirm').hidden = true;
  profiles.mutationBusy = true;
  updateProfileControls();
  let confirm = false;
  await task.run(async () => {
    // Capture all write inputs before yielding; edits affect the next save only.
    const parameters = request ? null : parseParameters(control('profile-json').value);
    const own = profiles.loaded?.store === store && profiles.loaded.name === name;
    // Ask the store itself: the shown list may be stale or not loaded yet.
    if (!overwrite && !own && (await command<string[]>('profiles_list', { store })).includes(name)) {
      confirm = current();
      task.message(`Profile "${name}" already exists; nothing was saved.`);
      return;
    }
    if (request) {
      await command('profiles_save_request', { store, name, request });
      if (current()) {
        const saved = await command<Json>('profiles_get', { store, name });
        if (current()) showProfileParameters(saved);
      }
    } else {
      await command('profiles_save', { store, name, parameters });
    }
    if (current()) profiles.loaded = { store, name };
    task.message(`Saved profile "${name}".`);
    if (navigation === state.libraryRevision && store === control('store').value) await loadProfiles(false);
  });
  profiles.mutationBusy = false;
  updateProfileControls();
  if (confirm) {
    profiles.overwriteTarget = { store, name, revision };
    $('overwrite-text').textContent = `Overwrite the saved profile "${name}"? This cannot be undone.`;
    $('overwrite-confirm').hidden = false;
    $('keep-existing').focus();
  } else if (overwrite && current()) {
    saveButton().focus();
  }
}

async function confirmOverwrite() {
  const target = profiles.overwriteTarget;
  if (!target) return;
  if (target.revision !== profiles.revision || target.store !== control('store').value || target.name !== control('profile-name').value) return;
  await saveProfile(true);
}

async function deleteProfile() {
  const target = profiles.deleteTarget;
  if (!target || profiles.mutationBusy || profiles.loading) return;
  if (target.revision !== profiles.revision || target.store !== control('store').value || target.name !== control('profile-name').value) return;
  const navigation = state.libraryRevision;
  const task = beginTask('profiles-status', editorIsCurrent(target.revision, navigation, target.store));
  profiles.deleteTarget = null;
  $('delete-confirm').hidden = true;
  profiles.mutationBusy = true;
  updateProfileControls();
  await task.run(async () => {
    const deleted = await command<boolean>('profiles_delete', { store: target.store, name: target.name });
    profiles.loaded = null;
    task.message(deleted ? `Deleted profile "${target.name}".` : `Profile "${target.name}" was not found; nothing was deleted.`);
    if (navigation === state.libraryRevision && target.store === control('store').value) await loadProfiles(false);
  });
  profiles.mutationBusy = false;
  updateProfileControls();
  if (task.current()) $('delete-profile').focus();
}

function saveConfiguration(navigate: (flow: Flow) => void) {
  try {
    const request = currentRequest();
    profiles.pendingRequest = request;
    control('profile-json').value = JSON.stringify(request, null, 2);
    $<HTMLTextAreaElement>('profile-json').readOnly = true;
    $('profile-json-label').textContent = 'Request to resolve in Rust (read-only)';
    // A name left over from another profile must not be reused for this configuration.
    profiles.loaded = null;
    control('profile-name').value = '';
    navigate('profiles');
    control('profile-flow').value = state.previousFlow;
    control('profile-name').focus();
  } catch (error) {
    $('plan-error').textContent = errorMessage(error);
  }
}

function useProfile(navigate: (flow: Flow) => void) {
  try {
    if (profiles.pendingRequest) throw new Error('Save this configuration first so Rust can resolve its reusable parameters.');
    const data = parseParameters(control('profile-json').value);
    control('advanced').value = JSON.stringify(data, null, 2);
    const destination = profileDestination(data, control('profile-flow').value as Flow);
    if (destination.engine) control('engine').value = destination.engine;
    navigate(destination.flow);
    $('plan-state').textContent = 'Profile loaded as the final settings layer. Edit Additional settings and review a fresh plan before starting.';
  } catch (error) {
    $('profiles-status').textContent = errorMessage(error);
  }
}

export function setupProfiles(navigate: (flow: Flow) => void) {
  const editorChanged = () => {
    invalidateProfileEditor();
    invalidateStatus('profiles-status');
  };
  $('load-profiles').addEventListener('click', () => void loadProfiles());
  $('profile-list').addEventListener('click', event => {
    const button = (event.target as HTMLElement).closest<HTMLButtonElement>('[data-profile]');
    if (button) void readProfile(button.dataset.profile!);
  });
  $('profile-form').addEventListener('input', editorChanged);
  $('profile-form').addEventListener('change', editorChanged);
  $('store').addEventListener('input', () => {
    profiles.generation++;
    editorChanged();
    $('profile-list').replaceChildren();
  });
  $('profile-form').addEventListener('submit', event => {
    event.preventDefault();
    void saveProfile();
  });
  $('save-config').addEventListener('click', () => saveConfiguration(navigate));
  $('use-profile').addEventListener('click', () => useProfile(navigate));
  $('delete-profile').addEventListener('click', () => {
    if (profiles.mutationBusy || profiles.loading) return;
    const name = control('profile-name').value;
    profiles.deleteTarget = { store: control('store').value, name, revision: profiles.revision };
    profiles.overwriteTarget = null;
    $('overwrite-confirm').hidden = true;
    $('delete-text').textContent = `Delete the saved profile "${name}"? This cannot be undone.`;
    $('delete-confirm').hidden = false;
    $('keep-profile').focus();
  });
  $('keep-profile').addEventListener('click', () => {
    profiles.deleteTarget = null;
    $('delete-confirm').hidden = true;
    $('delete-profile').focus();
  });
  $('confirm-delete').addEventListener('click', () => void deleteProfile());
  $('keep-existing').addEventListener('click', () => {
    profiles.overwriteTarget = null;
    $('overwrite-confirm').hidden = true;
    saveButton().focus();
  });
  $('confirm-overwrite').addEventListener('click', () => void confirmOverwrite());
}
