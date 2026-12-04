// İlk açılış kurulum sihirbazı: dil → iş takip → kod barındırma ve depo → ajan → proje profili → özet.
// Ayar yoksa ya da belirteç eksikse kendiliğinden açılır; Ayarlar'dan ve panodaki kurulum uyarısından yeniden açılır.
// Kayıt mevcut save_settings komutuyla yapılır (aynı doğrulama); bağlantı denemesi kaydetmeden probe_connection ile.
import { invoke } from '@tauri-apps/api/core';
import { locale, t, type Locale } from './i18n';
import type { CheckResult, Config, Dashboard } from './main';

export type WizardHost = {
  dashboard: () => Dashboard;
  setDashboard: (d: Dashboard) => void;
  render: () => void;
  changeLocale: (next: Locale) => Promise<void>;
  esc: (value: unknown) => string;
  icon: (name: string, size?: number) => string;
  checkRows: (list: CheckResult[]) => string;
  finish: (message: string) => Promise<void>;
};

type HostKind = Config['host']['kind'];
type TrackerKind = Config['tracker']['kind'];
type RemoteSuggestion = { kind: HostKind | null; url: string; repo: string };
type ProfileInfo = { exists: boolean; path: string; name: string; error: string | null; preview: string };
type RepoInfo = { exists: boolean; is_repo: boolean; remote: string; suggestion: RemoteSuggestion | null; author_name: string; author_email: string; base_branch: string; worktree_root: string; profile: ProfileInfo };
type AgentCli = { id: string; name: string; found: boolean; path: string };
type Step = 'language' | 'tracker' | 'host' | 'agent' | 'profile' | 'summary';
type Busy = '' | 'tracker' | 'host' | 'inspect' | 'agents' | 'save';

const STEPS: Step[] = ['language', 'tracker', 'host', 'agent', 'profile', 'summary'];
const TRACKER_LABELS: Record<TrackerKind, string> = { youtrack: 'YouTrack', jira_cloud: 'Jira Cloud', jira_dc: 'Jira Data Center' };
const HOST_LABELS: Record<HostKind, string> = { gitlab: 'GitLab', github: 'GitHub' };
const LIST_PATHS = new Set(['tracker.states.closed', 'host.reviewers', 'host.assignees']);
// Seçilen iş takip türüne göre durum adlarının varsayılanları (YouTrack: model.rs TrackerStates::default ile aynı).
const STATE_DEFAULTS: Record<'youtrack' | 'jira', Config['tracker']['states']> = {
  youtrack: { start: 'In Progress', done: 'Done', reopen: 'Open', closed: ['Done', 'In Review', 'Fixed', 'Resolved', 'Closed', 'Testing'] },
  jira: { start: 'In Progress', done: 'Done', reopen: 'To Do', closed: ['Done', 'Closed', 'Resolved'] },
};
const READ_ONLY_CAPABLE = ['claude', 'codex'];

type State = {
  step: number; config: Config; trackerToken: string; hostToken: string;
  trackerChecks: CheckResult[] | null; hostChecks: CheckResult[] | null;
  repo: RepoInfo | null; inspectedPath: string; agents: AgentCli[] | null;
  busy: Busy; error: string; note: string; touched: Set<string>;
  /** Kayıtlı kod barındırma ayarı (kasada belirteç varken): depo önerisi bunların üstüne yazmaz. */
  savedHost: boolean;
};
let state: State | null = null;
let dirty = true;

export function wizardActive(): boolean { return state !== null; }
/** Sihirbaz durumu değiştiyse true; çizim bayrağı renderWizard'da sıfırlanır. */
export function wizardNeedsRender(): boolean { return dirty; }
export function openWizard(host: WizardHost): void {
  const config = JSON.parse(JSON.stringify(host.dashboard().config)) as Config;
  config.ui = { ...(config.ui ?? {}), locale: locale() };
  // Kasadaki belirteç kayıtlı (tür, adres) ile bağlıdır; öneri onu başka sunucuya yöneltmesin.
  const savedHost = Boolean(host.dashboard().has_host_token && config.host.url?.trim());
  state = { step: 0, config, trackerToken: '', hostToken: '', trackerChecks: null, hostChecks: null, repo: null, inspectedPath: '', agents: null, busy: '', error: '', note: '', touched: new Set(), savedHost };
  dirty = true;
}
export function closeWizard(): void { state = null; dirty = true; }

function getPath(config: Config, path: string): unknown {
  return path.split('.').reduce<unknown>((node, key) => (node as Record<string, unknown> | undefined)?.[key], config);
}
function setPath(config: Config, path: string, value: unknown): void {
  const keys = path.split('.');
  let node = config as unknown as Record<string, unknown>;
  for (const key of keys.slice(0, -1)) node = (node[key] ??= {}) as Record<string, unknown>;
  node[keys[keys.length - 1]] = value;
}
const parseList = (value: string) => value.split(',').map(item => item.trim()).filter(Boolean);
const isJira = (kind: TrackerKind) => kind === 'jira_cloud' || kind === 'jira_dc';

function applyTrackerKind(s: State, kind: TrackerKind): void {
  const before = s.config.tracker.kind;
  s.config.tracker.kind = kind;
  if (isJira(before) === isJira(kind) && before !== kind) return;
  s.config.tracker.states = { ...STATE_DEFAULTS[isJira(kind) ? 'jira' : 'youtrack'], closed: [...STATE_DEFAULTS[isJira(kind) ? 'jira' : 'youtrack'].closed] };
  s.config.tracker.query = isJira(kind) ? '' : 'for: me';
  s.trackerChecks = null;
}

/** Depo incelemesinin önerileri yalnız kullanıcının elle değiştirmediği alanlara yazılır. */
function applyRepo(s: State, info: RepoInfo): void {
  s.repo = info;
  const fill = (path: string, value: string | null | undefined) => {
    if (value && !s.touched.has(path)) setPath(s.config, path, value);
  };
  if (info.suggestion) {
    const suggestion = info.suggestion;
    const differs = (suggestion.kind && suggestion.kind !== s.config.host.kind) || suggestion.url !== s.config.host.url || suggestion.repo !== s.config.host.repo;
    if (s.savedHost) {
      // Kayıtlı tür ve adres değişmez (belirteç onlara bağlı); yalnız boş alanlar dolar, farklı öneri bilgi satırında kalır.
      if (!s.config.host.repo?.trim()) fill('host.repo', suggestion.repo);
      if (differs) s.note = t('wizard.suggestionDiffers', { kind: suggestion.kind ? HOST_LABELS[suggestion.kind] : '?', url: suggestion.url, repo: suggestion.repo });
    } else {
      if (suggestion.kind) fill('host.kind', suggestion.kind);
      fill('host.url', suggestion.url);
      fill('host.repo', suggestion.repo);
      s.note = t('wizard.suggestionApplied', { kind: HOST_LABELS[s.config.host.kind], repo: s.config.host.repo });
      s.hostChecks = null;
    }
  }
  fill('workspace.author_name', info.author_name);
  fill('workspace.author_email', info.author_email);
  fill('workspace.base_branch', info.base_branch);
  if (!s.config.workspace.workspace_root) fill('workspace.workspace_root', info.worktree_root);
}

async function inspect(host: WizardHost): Promise<void> {
  const s = state;
  if (!s) return;
  const path = s.config.workspace.repo_path.trim();
  if (!path) return;
  s.busy = 'inspect'; s.note = ''; dirty = true; host.render();
  try {
    const info = await invoke<RepoInfo>('inspect_repo', { repoPath: path });
    if (state !== s) return;
    s.inspectedPath = path;
    applyRepo(s, info);
  } catch (error) { if (state === s) s.error = String(error); }
  finally { if (state === s) { s.busy = ''; dirty = true; host.render(); } }
}

async function loadAgents(host: WizardHost): Promise<void> {
  const s = state;
  if (!s) return;
  s.busy = 'agents'; dirty = true; host.render();
  try {
    const agents = await invoke<AgentCli[]>('detect_agents');
    if (state !== s) return;
    s.agents = agents;
    // Seçili ajan kurulu değilse kurulu ilk ajan varsayılan olur.
    const current = agents.find(a => a.id === s.config.agent.backend);
    if (!current?.found) { const first = agents.find(a => a.found); if (first) selectAgent(s, first.id); }
  } catch (error) { if (state === s) s.error = String(error); }
  finally { if (state === s) { s.busy = ''; dirty = true; host.render(); } }
}

function selectAgent(s: State, id: string): void {
  s.config.agent.backend = id;
  // Salt okunur kipi olmayan ajanda inceleme turları yedek listedeki Claude ya da Codex ile koşar.
  if (!READ_ONLY_CAPABLE.includes(id)) {
    const fallback = s.config.agent.fallback ?? [];
    const found = s.agents?.find(a => READ_ONLY_CAPABLE.includes(a.id) && a.found);
    if (found && !fallback.some(b => READ_ONLY_CAPABLE.includes(b))) s.config.agent.fallback = [...fallback, found.id];
  }
}

async function probe(host: WizardHost, target: 'tracker' | 'host'): Promise<void> {
  const s = state;
  if (!s) return;
  s.busy = target; s.error = ''; dirty = true; host.render();
  try {
    const token = target === 'tracker' ? s.trackerToken : s.hostToken;
    const result = await invoke<CheckResult[]>('probe_connection', { config: s.config, target, token });
    if (state !== s) return;
    if (target === 'tracker') s.trackerChecks = result; else s.hostChecks = result;
  } catch (error) { if (state === s) s.error = String(error); }
  finally { if (state === s) { s.busy = ''; dirty = true; host.render(); } }
}

/** Adım geçişinde hafif doğrulama; asıl doğrulama kayıtta save_settings'te. Hata metni döner. */
function validate(s: State, host: WizardHost): string {
  const c = s.config;
  const d = host.dashboard();
  const https = (url: string) => url.trim().startsWith('https://');
  switch (STEPS[s.step]) {
    case 'tracker':
      if (!https(c.tracker.url)) return t('wizard.err.url');
      if (c.tracker.kind === 'jira_cloud' && !(c.tracker.email ?? '').includes('@')) return t('wizard.err.email');
      if (!c.tracker.project.trim()) return t('wizard.err.project');
      if (!s.trackerToken.trim() && !d.has_tracker_token) return t('wizard.err.token');
      return '';
    case 'host':
      if (!c.workspace.repo_path.trim()) return t('wizard.err.repoPath');
      if (c.host.kind === 'gitlab' && !https(c.host.url)) return t('wizard.err.url');
      if (c.host.kind === 'github' && c.host.url.trim() && !https(c.host.url)) return t('wizard.err.url');
      if (!c.host.repo.trim()) return t('wizard.err.repo');
      if (c.host.kind === 'github' && c.host.repo.trim().replace(/^\/+|\/+$/g, '').split('/').filter(Boolean).length !== 2) return t('wizard.err.ghRepo');
      if (!s.hostToken.trim() && !d.has_host_token) return t('wizard.err.token');
      if (!c.host.reviewers.length || !c.host.assignees.length) return t('wizard.err.people');
      if (c.host.kind === 'gitlab' && [...c.host.reviewers, ...c.host.assignees].some(id => !/^\d+$/.test(id))) return t('wizard.err.glNumeric');
      return '';
    case 'profile':
      if (!c.workspace.author_name.trim() || !c.workspace.author_email.includes('@')) return t('wizard.err.identity');
      if (!c.workspace.workspace_root.trim()) return t('wizard.err.worktree');
      return '';
    default:
      return '';
  }
}

async function enterStep(host: WizardHost, index: number): Promise<void> {
  const s = state;
  if (!s) return;
  s.step = Math.max(0, Math.min(STEPS.length - 1, index));
  s.error = '';
  dirty = true; host.render();
  const step = STEPS[s.step];
  if (step === 'agent' && !s.agents) await loadAgents(host);
  if (step === 'profile' && s.config.workspace.repo_path.trim() && s.inspectedPath !== s.config.workspace.repo_path.trim()) await inspect(host);
}

async function save(host: WizardHost): Promise<void> {
  const s = state;
  if (!s) return;
  s.busy = 'save'; s.error = ''; dirty = true; host.render();
  try {
    s.config.ui = { ...(s.config.ui ?? {}), locale: locale() };
    const result = await invoke<Dashboard>('save_settings', { config: s.config, trackerToken: s.trackerToken, hostToken: s.hostToken });
    if (state !== s) return;
    host.setDashboard(result);
    closeWizard();
    await host.finish(t('wizard.saved'));
  } catch (error) {
    if (state === s) { s.busy = ''; s.error = String(error); dirty = true; host.render(); }
  }
}

export function handleWizardInput(target: HTMLElement, host: WizardHost, isChange = false): void {
  const s = state;
  const field = target.closest<HTMLInputElement | HTMLSelectElement>('[data-wz]');
  if (!s || !field) return;
  const path = field.dataset.wz!;
  const value = field instanceof HTMLInputElement && field.type === 'checkbox' ? field.checked : field.value;
  if (path === 'tracker_token') { s.trackerToken = String(value); return; }
  if (path === 'host_token') { s.hostToken = String(value); return; }
  s.touched.add(path);
  if (path === 'tracker.kind') { if (isChange) { applyTrackerKind(s, value as TrackerKind); dirty = true; host.render(); } return; }
  if (LIST_PATHS.has(path)) setPath(s.config, path, parseList(String(value)));
  else setPath(s.config, path, typeof value === 'string' ? value.trim() : value);
  if (path.startsWith('tracker.')) s.trackerChecks = null;
  if (path.startsWith('host.')) s.hostChecks = null;
  if (!isChange) return;
  if (path === 'host.kind') { dirty = true; host.render(); }
  if (path === 'workspace.repo_path') void inspect(host);
}

export async function handleWizardClick(target: HTMLElement, host: WizardHost): Promise<void> {
  const s = state;
  const button = target.closest<HTMLElement>('[data-action]');
  if (!s || !button || button.hasAttribute('disabled')) return;
  const name = button.dataset.action;
  if (name === 'wz-skip') { closeWizard(); host.render(); return; }
  if (name === 'wz-back') { await enterStep(host, s.step - 1); return; }
  if (name === 'wz-goto') {
    const index = Number(button.dataset.step);
    // İleri adımlara yalnız önceki adımlar geçerliyse atlanır.
    if (index > s.step) { const error = validate(s, host); if (error) { s.error = error; dirty = true; host.render(); return; } }
    await enterStep(host, index); return;
  }
  if (name === 'wz-next') {
    const error = validate(s, host);
    if (error) { s.error = error; dirty = true; host.render(); return; }
    await enterStep(host, s.step + 1); return;
  }
  if (name === 'wz-locale') {
    const next = button.dataset.value === 'en' ? 'en' : 'tr';
    s.config.ui = { ...(s.config.ui ?? {}), locale: next };
    dirty = true;
    await host.changeLocale(next);
    return;
  }
  if (name === 'wz-test') { await probe(host, button.dataset.target === 'host' ? 'host' : 'tracker'); return; }
  if (name === 'wz-inspect') { await inspect(host); return; }
  if (name === 'wz-rescan') { s.agents = null; await loadAgents(host); return; }
  if (name === 'wz-agent') { selectAgent(s, button.dataset.id ?? 'claude'); dirty = true; host.render(); return; }
  if (name === 'wz-save') { await save(host); }
}

// ── Çizim ────────────────────────────────────────────────────────────────

function field(h: WizardHost, path: string, label: string, opts: { type?: string; placeholder?: string; hint?: string; value?: string } = {}): string {
  const s = state!;
  const raw = opts.value ?? getPath(s.config, path);
  const value = Array.isArray(raw) ? raw.join(', ') : String(raw ?? '');
  return `<label>${h.esc(label)}<input data-wz="${path}" type="${opts.type ?? 'text'}" value="${h.esc(value)}" ${opts.placeholder ? `placeholder="${h.esc(opts.placeholder)}"` : ''} autocomplete="off" />${opts.hint ? `<small>${h.esc(opts.hint)}</small>` : ''}</label>`;
}
function tokenField(h: WizardHost, path: 'tracker_token' | 'host_token', label: string, saved: boolean): string {
  const value = path === 'tracker_token' ? state!.trackerToken : state!.hostToken;
  return `<label>${h.esc(label)}<input data-wz="${path}" type="password" autocomplete="off" value="${h.esc(value)}" placeholder="${h.esc(saved ? t('settings.tokenSavedPlaceholder') : t('settings.tokenPlaceholder'))}" /></label>`;
}
function select(h: WizardHost, path: string, label: string, options: Record<string, string>): string {
  const current = String(getPath(state!.config, path) ?? '');
  return `<label>${h.esc(label)}<select data-wz="${path}">${Object.entries(options).map(([key, text]) => `<option value="${key}" ${key === current ? 'selected' : ''}>${h.esc(text)}</option>`).join('')}</select></label>`;
}
function testButton(h: WizardHost, target: 'tracker' | 'host'): string {
  const running = state!.busy === target;
  return `<div class="wizard-inline-actions"><button type="button" class="secondary-button" data-action="wz-test" data-target="${target}" ${state!.busy ? 'disabled' : ''}>${h.icon(running ? 'LoaderCircle' : 'Activity', 16)} ${running ? t('wizard.testing') : t('wizard.test')}</button></div>`;
}
function heading(title: string, note: string): string { return `<div class="wizard-step-head"><h2>${title}</h2><p>${note}</p></div>`; }

function languageStep(h: WizardHost): string {
  const current = locale();
  const option = (value: Locale, title: string, sub: string) => `<button type="button" class="wizard-choice ${current === value ? 'selected' : ''}" data-action="wz-locale" data-value="${value}"><strong>${title}</strong><small>${sub}</small>${current === value ? h.icon('CircleCheck', 18) : ''}</button>`;
  return `${heading(t('wizard.languageTitle'), t('wizard.languageNote'))}<div class="wizard-choices">${option('tr', 'Türkçe', 'tr')}${option('en', 'English', 'en')}</div>`;
}
function trackerStep(h: WizardHost): string {
  const c = state!.config;
  const d = h.dashboard();
  const kind = c.tracker.kind;
  const query = kind === 'youtrack'
    ? field(h, 'tracker.query', t('tracker.ytQuery'), { placeholder: 'for: me', hint: t('tracker.ytQueryHint') })
    : field(h, 'tracker.query', t('tracker.jql'), { placeholder: 'assignee = currentUser() AND statusCategory != Done', hint: t('tracker.jqlHint') });
  return `${heading(t('wizard.trackerTitle'), t('wizard.trackerNote'))}
    <div class="form-row">${select(h, 'tracker.kind', t('settings.kind'), TRACKER_LABELS)}${field(h, 'tracker.project', t('tracker.project'), { placeholder: 'ABC' })}</div>
    ${field(h, 'tracker.url', t('settings.serverUrl'), { type: 'url', placeholder: kind === 'youtrack' ? 'https://youtrack.example.com' : kind === 'jira_cloud' ? 'https://example.atlassian.net' : 'https://jira.example.com' })}
    ${kind === 'jira_cloud' ? field(h, 'tracker.email', t('tracker.email'), { type: 'email', placeholder: t('local.emailPlaceholder'), hint: t('tracker.emailHint') }) : ''}
    ${tokenField(h, 'tracker_token', t('tracker.token'), d.has_tracker_token)}
    ${kind === 'jira_dc' ? `<small class="wizard-hint">${t('tracker.patHint')}</small>` : ''}
    ${query}
    <details class="wizard-details"><summary>${t('wizard.statesTitle')}</summary><p>${t('wizard.statesNote')}</p>
      <div class="form-row">${field(h, 'tracker.states.start', t('tracker.start'))}${field(h, 'tracker.states.done', t('tracker.done'))}${field(h, 'tracker.states.reopen', t('tracker.reopen'))}</div>
      ${field(h, 'tracker.states.closed', t('tracker.closed'), { hint: t('tracker.closedHint') })}</details>
    ${testButton(h, 'tracker')}
    ${state!.trackerChecks ? h.checkRows(state!.trackerChecks) : ''}`;
}
function repoNote(h: WizardHost): string {
  const s = state!;
  if (s.busy === 'inspect') return `<small class="wizard-hint">${t('wizard.inspecting')}…</small>`;
  const info = s.repo;
  if (!info || s.inspectedPath !== s.config.workspace.repo_path.trim()) return '';
  if (!info.exists) return `<small class="wizard-hint warn">${t('wizard.repoMissing')}</small>`;
  if (!info.is_repo) return `<small class="wizard-hint warn">${t('wizard.repoNotGit')}</small>`;
  const lines = [info.remote ? h.esc(t('wizard.repoRemote', { remote: info.remote })) : t('wizard.repoNoRemote')];
  if (info.remote && info.suggestion && !info.suggestion.kind) lines.push(t('wizard.repoUnknownHost'));
  if (s.note) lines.push(h.esc(s.note));
  return `<small class="wizard-hint">${lines.join('<br>')}</small>`;
}
function hostStep(h: WizardHost): string {
  const c = state!.config;
  const d = h.dashboard();
  const github = c.host.kind === 'github';
  return `${heading(t('wizard.hostTitle'), t('wizard.hostNote'))}
    <div class="wizard-path-row">${field(h, 'workspace.repo_path', t('wizard.repoPath'), { placeholder: t('local.repoPlaceholder') })}<button type="button" class="secondary-button" data-action="wz-inspect" ${state!.busy ? 'disabled' : ''}>${h.icon('GitBranch', 16)} ${t('wizard.inspect')}</button></div>
    ${repoNote(h)}
    <div class="form-row">${select(h, 'host.kind', t('settings.kind'), HOST_LABELS)}${field(h, 'host.url', t('settings.serverUrl'), { type: 'url', placeholder: github ? 'https://github.com' : 'https://gitlab.example.com', hint: github ? t('host.urlHint') : '' })}</div>
    ${field(h, 'host.repo', github ? t('host.ghRepo') : t('host.glRepo'), { placeholder: github ? 'owner/repo' : 'group/project' })}
    ${tokenField(h, 'host_token', t('host.token'), d.has_host_token)}
    <div class="form-row">${field(h, 'host.reviewers', github ? t('host.ghReviewers') : t('host.glReviewers'), { placeholder: github ? t('host.ghReviewersPlaceholder') : '3' })}${field(h, 'host.assignees', github ? t('host.ghAssignees') : t('host.glAssignees'), { placeholder: github ? t('host.ghAssigneesPlaceholder') : '10' })}</div>
    <small class="wizard-hint">${github ? t('host.ghHint') : t('host.glHint')}</small>
    ${testButton(h, 'host')}
    ${state!.hostChecks ? h.checkRows(state!.hostChecks) : ''}`;
}
function agentStep(h: WizardHost): string {
  const s = state!;
  if (s.busy === 'agents' || !s.agents) return `${heading(t('wizard.agentTitle'), t('wizard.agentNote'))}<p class="wizard-hint">${h.icon('LoaderCircle', 16)}</p>`;
  const selected = s.config.agent.backend;
  const rows = s.agents.map(agent => `<button type="button" class="wizard-choice ${agent.id === selected ? 'selected' : ''} ${agent.found ? '' : 'missing'}" data-action="wz-agent" data-id="${h.esc(agent.id)}"><strong>${h.esc(agent.name)}</strong><small>${agent.found ? `${t('wizard.agentFound')} · ${h.esc(agent.path)}` : t('wizard.agentMissing')}</small>${agent.id === selected ? h.icon('CircleCheck', 18) : ''}</button>`).join('');
  const none = s.agents.every(a => !a.found) ? `<div class="wizard-error">${t('wizard.agentNone')}</div>` : '';
  let readOnly = '';
  if (!READ_ONLY_CAPABLE.includes(selected)) {
    const name = s.agents.find(a => a.id === selected)?.name ?? selected;
    const fallback = s.config.agent.fallback.find(b => READ_ONLY_CAPABLE.includes(b));
    const fallbackName = s.agents.find(a => a.id === fallback)?.name;
    readOnly = `<small class="wizard-hint">${h.esc(fallbackName ? t('wizard.agentReadOnly', { name, fallback: fallbackName }) : t('wizard.agentReadOnlyMissing', { name }))}</small>`;
  }
  return `${heading(t('wizard.agentTitle'), t('wizard.agentNote'))}<div class="wizard-choices vertical">${rows}</div>${none}${readOnly}
    <div class="wizard-inline-actions"><button type="button" class="secondary-button" data-action="wz-rescan">${h.icon('RefreshCw', 16)} ${t('wizard.agentRescan')}</button></div>`;
}
function profileStep(h: WizardHost): string {
  const s = state!;
  const info = s.repo && s.inspectedPath === s.config.workspace.repo_path.trim() ? s.repo.profile : null;
  let profile: string;
  if (s.busy === 'inspect') profile = `<p class="wizard-hint">${t('wizard.inspecting')}…</p>`;
  else if (!info) profile = `<p class="wizard-hint">${t('wizard.profileNotInspected')}</p>`;
  else if (info.exists) profile = `<div class="wizard-profile ${info.error ? 'warn' : ''}"><strong>${h.esc(info.error ? t('wizard.profileError', { error: info.error }) : t('wizard.profileFound', { name: info.name || info.path.split(/[\\/]/).slice(-2).join('/') }))}</strong><small>${h.esc(info.path)}</small>${info.preview ? `<pre>${h.esc(info.preview)}</pre>` : ''}</div>`;
  else profile = `<div class="wizard-profile"><strong>${t('wizard.profileGeneric')}</strong><small>${t('wizard.profileGenericNote')}</small></div>`;
  return `${heading(t('wizard.profileTitle'), '')}${profile}
    ${field(h, 'profile_path', t('local.profile'), { placeholder: t('local.profilePlaceholder'), hint: t('local.profileHint') })}
    <div class="form-row">${field(h, 'workspace.check_script', t('auto.checkScript'), { placeholder: t('auto.checkScriptPlaceholder') })}${field(h, 'workspace.test_command', t('auto.testCommand'), { placeholder: t('auto.testCommandPlaceholder') })}</div>
    <h3 class="wizard-subhead">${t('wizard.identityTitle')}</h3>
    <div class="form-row">${field(h, 'workspace.author_name', t('local.authorName'), { placeholder: t('local.authorNamePlaceholder') })}${field(h, 'workspace.author_email', t('local.authorEmail'), { type: 'email', placeholder: t('local.emailPlaceholder') })}</div>
    <div class="form-row">${field(h, 'workspace.workspace_root', t('local.worktree'), { placeholder: t('local.worktreePlaceholder') })}${field(h, 'workspace.base_branch', t('local.baseBranch'))}</div>`;
}
function summaryStep(h: WizardHost): string {
  const s = state!;
  const c = s.config;
  const token = (typed: string) => typed.trim() ? t('wizard.tokenNew') : t('wizard.tokenKept');
  const agent = s.agents?.find(a => a.id === c.agent.backend)?.name ?? c.agent.backend;
  const profile = s.repo?.profile.exists ? (s.repo.profile.name || s.repo.profile.path.split(/[\\/]/).slice(-2).join('/')) : c.profile_path || t('wizard.profileGenericShort');
  const checks = c.workspace.check_script || c.workspace.test_command || '-';
  const rows: [string, string][] = [
    [t('wizard.sumLanguage'), locale() === 'tr' ? 'Türkçe' : 'English'],
    [t('wizard.sumTracker'), `${TRACKER_LABELS[c.tracker.kind]} · ${c.tracker.url} · ${c.tracker.project} · ${token(s.trackerToken)}`],
    [t('wizard.sumHost'), `${HOST_LABELS[c.host.kind]} · ${c.host.url || 'https://github.com'} · ${c.host.repo} · ${token(s.hostToken)}`],
    [t('wizard.sumRepo'), `${c.workspace.repo_path} → ${c.workspace.base_branch}`],
    [t('wizard.sumAgent'), [agent, ...c.agent.fallback.filter(b => b !== c.agent.backend)].join(' → ')],
    [t('wizard.sumProfile'), profile],
    [t('wizard.sumChecks'), checks],
    [t('wizard.sumIdentity'), `${c.workspace.author_name} <${c.workspace.author_email}>`],
  ];
  return `${heading(t('wizard.summaryTitle'), t('wizard.summaryNote'))}<dl class="wizard-summary">${rows.map(([k, v]) => `<dt>${h.esc(k)}</dt><dd>${h.esc(v)}</dd>`).join('')}</dl>`;
}

export function renderWizard(h: WizardHost): string {
  const s = state!;
  dirty = false;
  const step = STEPS[s.step];
  const body = step === 'language' ? languageStep(h) : step === 'tracker' ? trackerStep(h) : step === 'host' ? hostStep(h) : step === 'agent' ? agentStep(h) : step === 'profile' ? profileStep(h) : summaryStep(h);
  const stepper = STEPS.map((name, i) => `<li class="${i < s.step ? 'done' : i === s.step ? 'current' : ''}"><button type="button" data-action="wz-goto" data-step="${i}" ${s.busy ? 'disabled' : ''}><span>${i < s.step ? h.icon('Check', 13) : i + 1}</span>${t(`wizard.step.${name}`)}</button></li>`).join('');
  const last = s.step === STEPS.length - 1;
  const primary = last
    ? `<button type="button" class="primary-button" data-action="wz-save" ${s.busy ? 'disabled' : ''}>${h.icon(s.busy === 'save' ? 'LoaderCircle' : 'Save', 16)} ${s.busy === 'save' ? t('wizard.saving') : t('wizard.save')}</button>`
    : `<button type="button" class="primary-button" data-action="wz-next" ${s.busy ? 'disabled' : ''}>${t('wizard.next')} ${h.icon('ArrowRight', 16)}</button>`;
  return `<div class="wizard"><div class="wizard-card">
    <header class="wizard-head"><div class="brand-mark">${h.icon('GitBranch', 22)}</div><div><h1>${t('wizard.title')}</h1><p>${t('wizard.subtitle')}</p></div><button type="button" class="secondary-button" data-action="wz-skip" ${s.busy === 'save' ? 'disabled' : ''}>${t('wizard.skip')}</button></header>
    <ol class="wizard-steps">${stepper}</ol>
    <section class="settings-card wizard-body">${body}</section>
    ${s.error ? `<div class="wizard-error">${h.icon('CircleAlert', 16)} ${h.esc(s.error)}</div>` : ''}
    <footer class="wizard-foot"><span>${t('wizard.stepOf', { n: s.step + 1, total: STEPS.length })}</span><div class="settings-actions">${s.step > 0 ? `<button type="button" class="secondary-button" data-action="wz-back" ${s.busy ? 'disabled' : ''}>${t('wizard.back')}</button>` : ''}${primary}</div></footer>
  </div></div>`;
}
