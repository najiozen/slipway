import { showFatal } from './boot-guard';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { openUrl } from '@tauri-apps/plugin-opener';
import { createIcons, Activity, ArrowRight, Check, CircleAlert, CircleCheck, Code2, ExternalLink, GitBranch, GitMerge, LayoutDashboard, LoaderCircle, Pause, Play, RefreshCw, Save, Settings, ShieldCheck, Terminal, X } from 'lucide';
import './style.css';
import { localizeProgress, progressAt, queuedProgressAt, type JobProgress } from './progress';
import { dateLocale, fromTurkish, isLocale, locale, setLocale, storedLocale, systemLocale, t, tKey, type Locale } from './i18n';
import { renderWizard, wizardActive, openWizard, handleWizardClick, handleWizardInput, wizardNeedsRender, type WizardHost } from './wizard';

type TrackerConfig = { kind: 'youtrack' | 'jira_cloud' | 'jira_dc'; url: string; email?: string; project: string; query: string; states: { start: string; done: string; reopen: string; closed: string[] }; eligible_types: string[]; keep_open_issues: string[] };
type HostConfig = { kind: 'gitlab' | 'github'; url: string; repo: string; reviewers: string[]; assignees: string[]; squash: boolean; delete_source_branch: boolean };
type ClaudeSettings = { path: string; model: string; review_model: string; max_budget_usd: number; orchestrate: boolean; orchestrator_model: string; implementer_model: string; helper_model: string; config_dir: string };
type CodexSettings = { path: string; model: string; review_model: string; effort: string; sandbox: string };
type GeminiSettings = { path: string; model: string; extra_args: string[]; timeout_minutes: number; sandbox?: boolean };
type OpencodeSettings = { path: string; model: string; agent: string; extra_args: string[]; timeout_minutes: number };
type AgentConfig = { backend: string; fallback: string[]; timeout_minutes: number; max_turns: number; backends: { claude: ClaudeSettings; codex: CodexSettings; gemini?: GeminiSettings; opencode?: OpencodeSettings } };
type WorkspaceConfig = { repo_path: string; workspace_root: string; base_branch: string; author_name: string; author_email: string; node_bin_dir: string; check_script: string; test_command: string; visual_env_file: string };
type FlowConfig = {
  auto_start: boolean; poll_seconds: number; max_fix_rounds: number; max_review_rounds: number; max_ci_rounds: number; max_diff_lines: number; large_diff_stops: boolean; magnet_stop_globs: string[];
  require_mr_approval: boolean; allow_unverified_unchanged_tree: boolean; pipeline_wait_minutes: number; check_timeout_minutes: number; bench_enabled: boolean; bench_pack: string; bench_timeout_minutes: number;
  auto_resume: boolean; keep_awake: boolean; split_guard_lines: number; auto_approve: boolean; magnet_small_ok: boolean; magnet_small_lines: number; contract_drift_check: boolean; cleanup_enabled: boolean; ci_retry_infra_only: boolean; base_sync_on_conflict_only: boolean;
};
export type Config = { schema_version: number; tracker: TrackerConfig; host: HostConfig; agent: AgentConfig; workspace: WorkspaceConfig; profile_path: string; flow: FlowConfig; ui: { locale: string } };
type Issue = { id: string; summary: string; description: string; project: string; kind: string; state: string; url: string; updated: number; mr_url: string | null; mr_state: string | null; mr_iid: number | null; mr_pipeline: string | null; mr_merge_status: string | null; open_dependencies?: string[]; auto_start_block?: string | null };
type CheckStep = { name: string; ok: boolean; duration_s: number; summary: string; log_path: string; infra?: boolean };
type FailedTest = { file: string; name: string; step: string; area: string; message: string; related: boolean | null; classification: string; reason: string };
type CheckSummary = { ok: boolean; ok_strict: boolean; infra_error: boolean; infra_message: string | null; base_ref: string; finished_at: string; duration_s: number; areas: string[]; diff_lines: number; steps: CheckStep[]; failed_tests: FailedTest[]; warnings: string[]; failures_md: string; baseline?: string; baseline_reason?: string | null };
type FailedJob = { id: number; name: string; stage: string; allow_failure: boolean; web_url: string };
type PipelineInfo = { id: number; sha: string; status: string; web_url: string; failed_jobs: FailedJob[]; updated_at: string };
type ClaudeReport = { status: string; files: string[]; commit_title: string; commit_body: string; migration_added: boolean; magnet_files: string[]; new_env_vars: string[] };
type Job = {
  id: string; issue_id: string; title: string; branch: string; base_branch: string; worktree: string; status: string; message: string; logs: string[];
  mr_url: string | null; mr_iid: number | null; ci_status: string | null; session_id: string; created_at: string; updated_at: string;
  phase_started_at?: string | null; progress?: JobProgress | null;
  fix_round: number; review_round: number; ci_round: number; report: ClaudeReport | null; checks: CheckSummary | null; pipeline: PipelineInfo | null; advice?: { summary: string; options: { label: string; description: string; action: string; instruction: string; recommended: boolean }[] } | null; advice_pending?: boolean; advice_chat?: { question: string; answer: string }[]; bench?: { pack: string; base_sha: string; base_dir: string; after_dir: string; rc: number; regression: boolean; summary: string } | null;
  stop_reason: string | null; resume_phase: string | null; retry_at?: string | null; acknowledged: string[]; approval_notes?: string[]; commits: string[]; diff_lines: number;
};
type UsageWindow = { utilization: number; resets_at: string | null };
type ClaudeUsage = { five_hour: UsageWindow | null; seven_day: UsageWindow | null; error: string | null };
type CleanupSummary = { at: string; dry_run: boolean; worktrees: string[]; branches: string[]; stacks: string[]; dirs: string[]; check_files: number; patches: string[]; bytes: number; kept: string[]; errors: string[] };
export type Dashboard = { config: Config; issues: Issue[]; jobs: Job[]; has_tracker_token: boolean; has_host_token: boolean; tokens_checked?: boolean; initialized: boolean; last_cleanup?: CleanupSummary | null; codex_limited_until?: string | null; profile_approval?: ProfileApproval | null };
type ProfileApproval = { path: string; digest: string; scripts: string[]; deny_extra: string[] };
export type CheckResult = { name: string; ok: boolean; detail: string; code?: string };
type PlatformCapabilities = { os: string; sleep_inhibit: boolean; sleep_inhibit_method?: string; can_start_docker?: boolean; bash?: string };

const icons = { Activity, ArrowRight, Check, CircleAlert, CircleCheck, Code2, ExternalLink, GitBranch, GitMerge, LayoutDashboard, LoaderCircle, Pause, Play, RefreshCw, Save, Settings, ShieldCheck, Terminal, X };
const root = document.querySelector<HTMLDivElement>('#app')!;
let dashboard: Dashboard | null = null;
let view: 'overview' | 'jobs' | 'settings' = 'overview';
let selectedIssue = '';
let selectedJob = '';
let busy = false;
let toast = '';
let checks: CheckResult[] = [];
let usage: ClaudeUsage | null = null;
let usageBackend: string | null = null;
let platform: PlatformCapabilities | null = null;
let wizardAutoShown = false;

const ACTIVE_STATUSES = new Set(['queued', 'checking', 'preparing', 'coding', 'fixing', 'checking_local', 'benchmarking', 'reviewing', 'staging', 'committing', 'syncing_base', 'pushing', 'creating_mr', 'watching_ci', 'ci_fixing', 'stopping', 'testing']);
// Elle kapatılabilen durumlar (rules::can_close ile aynı).
const CLOSABLE = new Set(['awaiting_approval', 'needs_attention', 'stopped', 'done', 'failed', 'error', 'mr_open', 'waiting_limit', 'base_broken']);
const ACKNOWLEDGEABLE = new Set(['migration_added', 'magnet_files', 'diff_too_large', 'max_review_rounds', 'incomplete', 'split_proposed']);

function esc(input: unknown): string {
  return String(input ?? '').replace(/[&<>"']/g, char => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[char]!);
}
function icon(name: string, size = 18): string {
  const kebab = name.replace(/([a-z0-9])([A-Z])/g, '$1-$2').toLowerCase();
  return `<i data-lucide="${kebab}" style="width:${size}px;height:${size}px"></i>`;
}
function renderIcons(): void { createIcons({ icons, attrs: { 'stroke-width': 1.8 } }); }
function statusLabel(status: string): string { return tKey(`status.${status}`, status); }
function statusClass(status: string): string {
  if (status === 'done' || status === 'mr_open') return 'success';
  if (status === 'needs_attention' || status === 'stopped' || status === 'awaiting_approval' || status === 'waiting_limit' || status === 'base_broken') return 'warning';
  if (ACTIVE_STATUSES.has(status) && status !== 'queued') return 'active';
  return 'neutral';
}
function displayedProgress(job: Job): JobProgress {
  const p = progressAt(localizeProgress(job.progress!, job.status, job.retry_at), job.phase_started_at);
  if (job.status !== 'queued' || (job.resume_phase && !['prepare', 'code', 'local_checks', 'bench', 'review'].includes(job.resume_phase))) return p;
  const blocker = dashboard?.jobs.find(item => item.progress?.slot_active);
  return queuedProgressAt(p, blocker?.progress ?? undefined, blocker?.phase_started_at);
}

function progressMarkup(job: Job): string {
  if (!job.progress) return '';
  const p = displayedProgress(job);
  const text = `%${p.percent} · ${p.label}`;
  return `<div class="job-progress ${esc(p.tone)}" data-progress-job="${esc(job.id)}">
    <div class="job-progress-text"><span>${esc(text)}</span></div>
    <div class="job-progress-track" role="progressbar" aria-label="${esc(job.issue_id)} · ${esc(p.phase_name)}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="${p.percent}" aria-valuetext="${esc(p.phase_name)} · ${esc(text)}"><span style="width:${p.percent}%"></span></div>
  </div>`;
}

// Yalnız göstergeler güncellenir: form, günlük kaydırması ve seçili iş korunur.
function tickJobProgress(): void {
  if (!dashboard || document.hidden) return;
  const jobs = new Map(dashboard.jobs.map(job => [job.id, job]));
  document.querySelectorAll<HTMLElement>('[data-progress-job]').forEach(element => {
    const job = jobs.get(element.dataset.progressJob ?? '');
    if (!job?.progress) return;
    const p = displayedProgress(job);
    const text = `%${p.percent} · ${p.label}`;
    const label = element.querySelector('.job-progress-text span');
    if (label) label.textContent = text;
    const track = element.querySelector('[role="progressbar"]');
    track?.setAttribute('aria-valuenow', String(p.percent));
    track?.setAttribute('aria-valuetext', `${p.phase_name} · ${text}`);
    const fill = element.querySelector<HTMLElement>('.job-progress-track > span');
    if (fill) fill.style.width = `${p.percent}%`;
  });
}

function stopReasonLabel(reason: string): string { return tKey(`stop.${reason}`, reason); }
const finishedStates = new Set(['Done', 'Fixed', 'Resolved', 'Closed']);
function isMerged(issue: Issue): boolean { return issue.mr_state === 'merged'; }
function isFinished(issue: Issue): boolean { return finishedStates.has(issue.state) || isMerged(issue); }
function inReview(issue: Issue): boolean { return !isFinished(issue) && (issue.mr_state === 'opened' || !!linkedJob(issue.id)?.mr_url); }
function pipelineLabel(status: string | null | undefined): string {
  const code = status === 'created' ? 'pending' : status ?? '';
  return tKey(`pipeline.${code}`, t('pipeline.none'));
}
// GitLab detailed_merge_status → kısa karşılık. Bilinmeyen değer olduğu gibi gösterilir.
const MERGE_ALIASES: Record<string, string> = {
  blocked_status: 'waiting_other', merge_request_blocked: 'waiting_other',
  unchecked: 'checking', preparing: 'checking', approvals_syncing: 'checking',
};
function mergeLabel(status: string | null | undefined): string {
  if (!status) return t('merge.unknown');
  return tKey(`merge.${MERGE_ALIASES[status] ?? status}`, status);
}
// Slipway işinin açık MR'ı: canlı pipeline ve birleştirme durumu (iş listesi her eşitlemede GitLab'dan tazelenir).
function mrLive(job: Job): { open: boolean; pipeline: string | null; merge: string | null; text: string; tone: string } | null {
  if (!job.mr_url) return null;
  const issue = dashboard?.issues.find(i => i.id === job.issue_id);
  const state = issue?.mr_iid === job.mr_iid ? issue?.mr_state ?? 'opened' : 'opened';
  if (state === 'merged') return { open: false, pipeline: null, merge: null, text: t('mr.merged'), tone: 'success' };
  if (state === 'closed') return { open: false, pipeline: null, merge: null, text: t('mr.closed'), tone: 'neutral' };
  const pipeline = (issue?.mr_iid === job.mr_iid ? issue?.mr_pipeline : null) ?? job.ci_status ?? null;
  const merge = issue?.mr_iid === job.mr_iid ? issue?.mr_merge_status ?? null : null;
  const tone = merge === 'mergeable' && pipeline === 'success' ? 'success' : (merge === 'conflict' || pipeline === 'failed' || merge === 'requested_changes') ? 'warning' : 'active';
  return { open: true, pipeline, merge, text: `${pipelineLabel(pipeline)} · ${mergeLabel(merge)}`, tone };
}
function reviewLabel(issue: Issue): string {
  const job = linkedJob(issue.id);
  if (job && ACTIVE_STATUSES.has(job.status)) return statusLabel(job.status);
  const pipeline = issue.mr_pipeline ?? job?.ci_status ?? null;
  if (issue.mr_merge_status === 'mergeable' && pipeline === 'success') return t('issue.readyToMerge');
  return `${pipelineLabel(pipeline)} · ${mergeLabel(issue.mr_merge_status)}`;
}
function issueStatusLabel(issue: Issue): string {
  if (isMerged(issue)) return t('issue.merged');
  if (isFinished(issue)) return t('issue.done');
  const job = linkedJob(issue.id);
  if (inReview(issue)) return reviewLabel(issue);
  if (job) return statusLabel(job.status);
  return isRunnable(issue) ? t('issue.ready') : t('issue.watching');
}
function issueTone(issue: Issue): string {
  if (isFinished(issue)) return 'success';
  const job = linkedJob(issue.id);
  // Yeşil yalnız pipeline geçince: "mergeable" eşitleme anındaki anlık değer, sırada bekleyen pipeline'ı yeşil gösteriyordu.
  if (inReview(issue)) {
    const pipeline = issue.mr_pipeline ?? job?.ci_status ?? null;
    if (issue.mr_merge_status === 'conflict' || issue.mr_merge_status === 'requested_changes' || pipeline === 'failed') return 'warning';
    return pipeline === 'success' && issue.mr_merge_status === 'mergeable' ? 'success' : 'active';
  }
  return job ? statusClass(job.status) : '';
}
function isRunnable(issue: Issue): boolean {
  if (!dashboard) return false;
  return issue.project === dashboard.config.tracker.project && dashboard.config.tracker.eligible_types.some(t => t.toLowerCase() === issue.kind.toLowerCase()) &&
    !isFinished(issue) && issue.state !== 'In Review' && issue.state !== 'Testing' &&
    !dashboard.jobs.some(job => job.issue_id === issue.id);
}
function linkedJob(id: string): Job | undefined { return dashboard?.jobs.find(job => job.issue_id === id); }
function preferredIssue(issues: Issue[]): string {
  return issues.find(isRunnable)?.id ?? issues.find(issue => !isFinished(issue))?.id ?? issues[0]?.id ?? '';
}
// Açılışta tokenlar anahtar zincirinden arka planda okunur; okunana dek token eksik sayılmaz ("denetleniyor").
function tokensPending(): boolean { return dashboard?.tokens_checked === false; }
function tokenPill(has: boolean): string {
  return tokensPending() && !has ? `<span class="connection-pill">${t('token.checking')}</span>` : `<span class="connection-pill ${has ? 'connected' : ''}">${has ? t('token.saved') : t('token.required')}</span>`;
}
function readiness(): { ready: boolean; missing: string[]; checking: boolean } {
  const d = dashboard;
  if (!d) return { ready: false, missing: [], checking: false };
  const c = d.config;
  const checking = tokensPending();
  const missing = [
    !c.tracker.url || (!d.has_tracker_token && !checking) ? t('missing.connection', { name: TRACKER_KINDS[c.tracker.kind] ?? t('missing.trackerGeneric') }) : '',
    !c.host.url || (!d.has_host_token && !checking) ? t('missing.connection', { name: HOST_KINDS[c.host.kind] ?? t('missing.hostGeneric') }) : '',
    !c.workspace.repo_path ? t('missing.repo') : '',
    !c.workspace.workspace_root ? t('missing.worktree') : '',
    !c.workspace.check_script && !c.workspace.test_command ? t('missing.checkScript') : '',
    !c.workspace.author_name || !c.workspace.author_email ? t('missing.identity') : '',
  ].filter(Boolean);
  return { ready: missing.length === 0 && !checking, missing, checking };
}
function resetText(iso: string): string {
  const at = new Date(iso);
  const minutes = Math.max(0, Math.round((at.getTime() - Date.now()) / 60000));
  if (minutes < 60) return t('time.inMinutes', { n: minutes });
  if (minutes < 24 * 60) return t('time.inHours', { h: Math.floor(minutes / 60), m: minutes % 60 });
  return at.toLocaleString(dateLocale(), { weekday: 'short', hour: '2-digit', minute: '2-digit' });
}
function usageBox(): string {
  const codex = dashboard?.config.agent.backend === 'codex';
  const limited = dashboard?.codex_limited_until;
  const row = (label: string, w: UsageWindow | null, idle: string) => {
    const pct = Math.min(100, Math.round(w?.utilization ?? 0));
    return `<div class="usage-row"><div class="usage-head"><span>${label}</span><b>${pct}%</b></div><div class="usage-track"><i class="${pct >= 90 ? 'hot' : pct >= 70 ? 'warm' : ''}" style="width:${pct}%"></i></div><small>${w?.resets_at ? esc(t('usage.resets', { when: resetText(w.resets_at) })) : idle}</small></div>`;
  };
  if (codex) {
    const body = !usage ? '' : usage.error ? `<small class="usage-error">${esc(usage.error)}</small>` : `${row(t('usage.fiveHour'), usage.five_hour, t('usage.noSession'))}${row(t('usage.weekly'), usage.seven_day, '')}`;
    return `<div class="usage-box"><div class="nav-group-label">${t('usage.codexTitle')}</div><div class="usage-row"><div class="usage-head"><span>${t('usage.status')}</span><b>${limited ? t('usage.limitReached') : t('usage.available')}</b></div><small>${limited ? `${esc(t('usage.limitLifts', { when: resetText(limited) }))}${!dashboard?.config.agent.fallback.includes('claude') ? '' : t('usage.continuingWithClaude')}` : t('usage.noLimit')}</small></div>${body}</div>`;
  }
  if (!usage) return '';
  const body = usage.error ? `<small class="usage-error">${esc(usage.error)}</small>` : `${row(t('usage.fiveHour'), usage.five_hour, t('usage.noSession'))}${row(t('usage.weekly'), usage.seven_day, '')}`;
  return `<div class="usage-box"><div class="nav-group-label">${t('usage.claudeTitle')}</div>${body}</div>`;
}
async function loadUsage(): Promise<void> {
  const backend = dashboard?.config.agent.backend;
  if (!backend) return;
  try {
    const result = await invoke<ClaudeUsage>('claude_usage');
    if (backend !== dashboard?.config.agent.backend) return;
    usage = result; scheduleRender();
  } catch { /* gösterge gizli kalır */ }
}
function profileApprovalBanner(): string {
  const pending = dashboard?.profile_approval;
  if (!pending) return '';
  const list = (items: string[]) => items.length ? items.map(item => `<code>${esc(item)}</code>`).join(', ') : t('common.none');
  return `<div class="stop-reason profile-approval"><div>${icon('CircleAlert', 20)}<span><strong>${t('profile.approvalTitle')}</strong><small>${esc(t('profile.approvalBody', { path: pending.path }))}</small><small>${t('profile.scripts')}: ${list(pending.scripts)}</small><small>${t('profile.denyExtra')}: ${list(pending.deny_extra)}</small></span></div><button data-action="approve-profile" data-digest="${esc(pending.digest)}">${t('profile.approve')} ${icon('Check', 16)}</button></div>`;
}
function shell(content: string): string {
  const { ready, missing, checking } = readiness();
  const waiting = checking && missing.length === 0;
  return `<div class="app-shell">
    <aside class="sidebar">
      <div class="brand"><div class="brand-mark">${icon('GitBranch', 22)}</div><div><strong>SLIPWAY</strong><small>${t('brand.subtitle')}</small></div></div>
      <div class="nav-group-label">${t('nav.workspace')}</div>
      <nav>
        <button class="nav-item ${view === 'overview' ? 'selected' : ''}" data-view="overview">${icon('LayoutDashboard')}<span>${t('nav.issues')}</span></button>
        <button class="nav-item ${view === 'jobs' ? 'selected' : ''}" data-view="jobs">${icon('Terminal')}<span>${t('nav.jobs')}</span><b>${dashboard?.jobs.length ?? 0}</b></button>
      </nav>
      <div class="sidebar-spacer"></div>
      <div class="nav-group-label">${t('nav.preferences')}</div>
      <nav><button class="nav-item ${view === 'settings' ? 'selected' : ''}" data-view="settings">${icon('Settings')}<span>${t('nav.settings')}</span></button></nav>
      ${usageBox()}
      <div class="sidebar-footer"><div class="status-dot ${ready ? 'online' : ''}"></div><div><strong>${ready ? t('footer.ready') : waiting ? t('footer.checking') : t('footer.setupNeeded')}</strong><small>${ready ? t('footer.localRunner') : waiting ? t('footer.readingTokens') : t('footer.completeSettings')}</small></div></div>
    </aside>
    <main class="main"><header class="topbar"><div class="breadcrumb">${t('nav.workspace')} <span>/</span> ${view === 'overview' ? t('nav.issues') : view === 'jobs' ? t('nav.jobs') : t('nav.settings')}</div><div class="top-actions"><span class="local-badge">${icon('ShieldCheck', 15)} ${t('top.localApp')}</span><button class="icon-button" data-action="refresh" title="${t('top.refresh')}" ${busy ? 'disabled' : ''}>${icon('RefreshCw')}</button></div></header>${profileApprovalBanner()}${content}</main>
    ${toast ? `<div class="toast">${esc(toast)}<button data-action="clear-toast">${icon('X', 14)}</button></div>` : ''}
  </div>`;
}
function metric(label: string, value: string | number, note: string, symbol: string, tone: string, split: [string, number][] = []): string {
  const parts = split.length ? `<div class="metric-split">${split.map(([name, count]) => `<span><b>${esc(count)}</b>${esc(name)}</span>`).join('')}</div>` : '';
  return `<div class="metric"><div class="metric-top"><span>${esc(label)}</span><div class="metric-icon ${tone}">${icon(symbol, 19)}</div></div><strong>${esc(value)}</strong><small>${esc(note)}</small>${parts}</div>`;
}
// Slipway'in açmadığı (İzlemede) işler için: kod barındırmada işin numarasıyla geçen tüm MR/PR'lar.
function hostSearchUrl(issueId: string): string {
  const c = dashboard!.config;
  if (c.host.kind === 'github') return `${(c.host.url || 'https://github.com').replace(/\/+$/, '')}/${c.host.repo}/pulls?q=${encodeURIComponent(`is:pr ${issueId}`)}`;
  return `${c.host.url.replace(/\/+$/, '')}/${c.host.repo}/-/merge_requests?scope=all&state=all&search=${encodeURIComponent(issueId)}`;
}
// Değişiklik isteğinin kısa adı: GitLab'da MR, GitHub'da PR.
function changeAbbr(): string { return dashboard?.config.host.kind === 'github' ? 'PR' : 'MR'; }
function issueCard(issue: Issue): string {
  const label = issueStatusLabel(issue);
  const tone = issueTone(issue);
  return `<button class="issue-row ${selectedIssue === issue.id ? 'chosen' : ''}" data-issue="${esc(issue.id)}">
    <div class="issue-id"><span class="issue-type ${issue.kind === 'Bug' ? 'bug' : ''}">${esc(issue.kind || t('issue.kindFallback'))}</span><strong>${esc(issue.id)}</strong></div>
    <div class="issue-main"><strong>${esc(issue.summary)}</strong><small>${esc(issue.project)} · ${esc(issue.state || t('issue.noState'))}${autoStartNote(issue)}</small></div>
    <span class="issue-progress ${tone}">${esc(label)}</span>${icon('ArrowRight', 17)}
  </button>`;
}
function autoStartNote(issue: Issue): string {
  if (!dashboard?.config.flow.auto_start || !issue.auto_start_block || linkedJob(issue.id) || isFinished(issue)) return '';
  return esc(t('issue.autoStartBlock', { reason: issue.auto_start_block }));
}
function issueSection(title: string, description: string, issues: Issue[], empty?: string): string {
  return `<div class="issue-section"><div class="issue-section-head"><div><h3>${esc(title)}</h3><p>${esc(description)}</p></div><span class="count-pill">${issues.length}</span></div>
    ${issues.length ? issues.map(issueCard).join('') : `<div class="issue-section-empty">${esc(empty ?? t('section.empty'))}</div>`}</div>`;
}
function detailPanel(): string {
  const issue = dashboard?.issues.find(item => item.id === selectedIssue);
  if (!issue) return `<div class="empty-detail"><div class="empty-icon">${icon('Code2', 28)}</div><h3>${t('detail.selectTitle')}</h3><p>${t('detail.selectNote')}</p></div>`;
  const job = linkedJob(issue.id);
  return `<div class="detail-panel"><div class="detail-head"><span class="eyebrow">${t('detail.eyebrow')}</span><h2>${esc(issue.id)}</h2><span class="badge ${issue.kind === 'Bug' ? 'bug' : ''}">${esc(issue.kind)}</span></div>
    <h3>${esc(issue.summary)}</h3><div class="detail-meta"><span>${t('detail.project')} <strong>${esc(issue.project)}</strong></span><span>${t('detail.state')} <strong>${esc(issue.state)}</strong></span>${issue.mr_iid ? `<span>MR <strong>!${issue.mr_iid} · ${esc(isMerged(issue) ? t('detail.merged') : issue.mr_state === 'closed' ? t('detail.closed') : reviewLabel(issue))}</strong></span>` : ''}</div>
    <div class="detail-description">${esc(issue.description || t('detail.noDescription'))}</div>
    ${job ? `<div class="linked-job"><div>${icon('GitBranch', 17)}<strong>${esc(job.branch)}</strong></div><span class="badge ${statusClass(job.status)}">${esc(statusLabel(job.status))}</span>${progressMarkup(job)}<p>${esc(job.message)}</p>${job.mr_url ? `<a href="${esc(job.mr_url)}" target="_blank" rel="noopener noreferrer">${esc(t('detail.openChange', { abbr: changeAbbr() }))} ${icon('ExternalLink', 14)}</a>` : ''}</div>` : ''}
    ${isRunnable(issue) ? `<label class="target-branch-label">${t('detail.targetBranch')} <input id="target-${esc(issue.id)}" value="${esc(dashboard!.config.workspace.base_branch)}" /></label>` : ''}
    <div class="detail-actions"><a class="text-link" href="${esc(issue.url)}" target="_blank" rel="noopener noreferrer">${t('detail.openIssue')} ${icon('ExternalLink', 15)}</a>
    ${(job?.mr_url || issue.mr_url) ? `<a class="text-link" href="${esc(job?.mr_url || issue.mr_url)}" target="_blank" rel="noopener noreferrer">${esc(t('detail.openChange', { abbr: changeAbbr() }))}${issue.mr_state && issue.mr_state !== 'opened' ? ` (${esc(issue.mr_state === 'merged' ? t('detail.merged') : issue.mr_state === 'closed' ? t('detail.closed') : issue.mr_state)})` : ''} ${icon('ExternalLink', 15)}</a>` : `<a class="text-link" href="${esc(hostSearchUrl(issue.id))}" target="_blank" rel="noopener noreferrer">${esc(t('detail.searchChange', { abbr: changeAbbr() }))} ${icon('ExternalLink', 15)}</a>`}
    ${isRunnable(issue) ? `<button class="primary-button" data-action="start" data-id="${esc(issue.id)}">${icon('Play', 16)} ${t('detail.start')}</button>` : ''}
    ${job ? `<button class="secondary-button" data-view="jobs" data-job="${esc(job.id)}">${t('detail.viewJob')}</button>` : ''}</div></div>`;
}
function overview(): string {
  const d = dashboard!;
  const assigned = d.issues.length;
  const readyIssues = d.issues.filter(isRunnable);
  const finishedIssues = d.issues.filter(isFinished);
  const reviewIssues = d.issues.filter(inReview);
  const monitoringIssues = d.issues.filter(issue => !isFinished(issue) && !isRunnable(issue) && !inReview(issue));
  const active = d.jobs.filter(job => ACTIVE_STATUSES.has(job.status)).length;
  const attention = d.jobs.filter(job => job.status === 'needs_attention').length;
  // Slipway'in açtığı MR'lar; birleşme durumu GitLab bağlantısından (iş listesindeki mr_state), kapananlar sayılmaz.
  const mrState = (job: Job) => d.issues.find(issue => issue.id === job.issue_id)?.mr_state ?? 'opened';
  const withMr = d.jobs.filter(job => !!job.mr_url && mrState(job) !== 'closed');
  const merged = withMr.filter(job => mrState(job) === 'merged').length;
  const awaitingMerge = withMr.length - merged;
  const r = readiness();
  return `<div class="page"><div class="page-heading"><div><span class="eyebrow">${t('overview.eyebrow')}</span><h1>${t('nav.issues')}</h1></div><button class="secondary-button" data-action="refresh" ${busy ? 'disabled' : ''}>${icon('RefreshCw', 16)} ${busy ? t('overview.refreshing') : t('overview.refresh')}</button></div>
  ${r.missing.length ? `<div class="setup-banner"><div>${icon('CircleAlert', 22)}<span><strong>${t('overview.setupTitle')}</strong><small>${esc(t('overview.missing', { list: r.missing.join(', ') }))}</small></span></div><div class="setup-banner-actions"><button data-action="open-wizard">${t('overview.openWizard')}</button><button data-view="settings">${t('overview.goSettings')} ${icon('ArrowRight', 16)}</button></div></div>` : ''}
  <div class="metrics">${metric(t('metric.ready'), readyIssues.length, t('metric.readyNote', { n: assigned }), 'Play', 'purple')}${metric(t('metric.active'), active, t('metric.activeNote'), 'Activity', 'blue')}${metric(t('metric.attention'), attention, t('metric.attentionNote'), 'CircleAlert', 'orange')}${metric(t('metric.mrs'), withMr.length, t('metric.mrsNote'), 'GitMerge', 'green', [[t('metric.awaitingMerge'), awaitingMerge], [t('metric.merged'), merged]])}</div>
  <div class="section-heading"><div><h2>${t('overview.assigned')}</h2><p>${t('overview.assignedNote')}</p></div><span class="count-pill">${esc(t('overview.issueCount', { n: assigned }))}</span></div>
  <div class="workspace-grid"><section class="issues-card">${d.issues.length ? `${issueSection(t('metric.ready'), t('section.readyNote', { types: d.config.tracker.eligible_types.join('/') }), readyIssues, t('section.readyEmpty'))}${issueSection(t('section.review'), t('section.reviewNote'), reviewIssues, t('section.reviewEmpty'))}${issueSection(t('section.watching'), t('section.watchingNote'), monitoringIssues)}${issueSection(t('section.done'), t('section.doneNote'), finishedIssues)}` : `<div class="empty-list">${icon('LayoutDashboard', 28)}<h3>${t('overview.noIssues')}</h3><p>${t('overview.noIssuesNote')}</p></div>`}</section><section class="detail-card">${detailPanel()}</section></div></div>`;
}
function adviceBox(job: Job): string {
  const a = job.advice;
  const options = a?.options.length ? a.options.map((o, i) => `<div class="advice-option ${o.recommended ? 'recommended' : ''}"><div><strong>${esc(o.label)}</strong>${o.recommended ? `<span class="advice-badge">${t('advice.recommended')}</span>` : ''}<small>${esc(o.description)}</small>${o.instruction ? `<details><summary>${t('advice.instruction')}</summary><p>${esc(o.instruction)}</p></details>` : ''}</div><button class="${o.recommended ? 'primary-button' : 'secondary-button'}" data-action="apply-advice" data-id="${esc(job.id)}" data-index="${i}" ${job.advice_pending ? 'disabled' : ''}>${icon(o.action === 'close' ? 'CircleX' : o.action === 'retry' ? 'Play' : 'RefreshCw', 16)} ${t('advice.apply')}</button></div>`).join('')
    : `<p class="advice-empty">${job.advice_pending ? t('advice.preparing') : t('advice.none')}</p>`;
  const chat = (job.advice_chat ?? []).map(t => `<div class="advice-q">${esc(t.question)}</div><div class="advice-a">${esc(t.answer)}</div>`).join('');
  return `<div class="advice-box"><div class="advice-head">${icon('Lightbulb', 20)}<div><strong>${t('advice.title')}</strong>${a?.summary ? `<small>${esc(a.summary)}</small>` : ''}</div><button class="icon-button" data-action="refresh-advice" data-id="${esc(job.id)}" title="${t('advice.refresh')}" ${job.advice_pending ? 'disabled' : ''}>${icon('RefreshCw', 16)}</button></div>
    ${options}
    <div class="advice-chat">${chat}${job.advice_pending && a ? `<div class="advice-a">${t('advice.replying')}</div>` : ''}</div>
    <div class="advice-ask"><textarea id="ask-${esc(job.id)}" rows="2" placeholder="${t('advice.askPlaceholder')}"></textarea><button class="secondary-button" data-action="ask-advice" data-id="${esc(job.id)}" ${job.advice_pending ? 'disabled' : ''}>${icon('Send', 16)} ${t('advice.ask')}</button></div></div>`;
}
function checksPanel(job: Job): string {
  const c = job.checks;
  if (!c) return '';
  // Tabanda doğrulanamayan (unknown) testler ayrı: işle ilgisi kanıtlanmadı (rules::is_unverified ile aynı kural).
  const unverified = c.failed_tests.filter(t => t.related !== true && t.classification === 'unknown');
  const related = c.failed_tests.filter(t => t.related === true || t.classification === 'related');
  const pre = c.failed_tests.filter(t => t.classification === 'pre-existing' || t.classification === 'flaky');
  const failureList = (list: FailedTest[]) => list.slice(0, 20).map(t => `<details class="failure"><summary><strong>${esc(t.file || t.step)}</strong> ${esc(t.name)} <em>${esc(t.classification)}${t.reason ? ` · ${esc(t.reason)}` : ''}</em></summary><pre>${esc(t.message)}</pre></details>`).join('');
  return `<div class="check-section"><div class="check-section-head">${icon(c.infra_error ? 'CircleAlert' : c.ok ? 'CircleCheck' : 'CircleAlert', 18)}<h3>${t('checks.title')}</h3><span>${c.infra_error ? t('checks.infra') : c.ok ? t('checks.passed') : t('checks.failed')} · ${esc(c.base_ref || '')} · ${esc(c.areas.join(', ') || t('checks.noAreas'))}${c.duration_s ? ` · ${t('common.seconds', { n: Math.round(c.duration_s) })}` : ''}</span><button class="icon-button" data-action="check-log" data-id="${esc(job.id)}" title="${t('checks.fullReport')}">${icon('Terminal', 16)}</button></div>
    ${c.infra_message ? `<div class="check-infra">${esc(c.infra_message)}</div>` : ''}
    <div class="checks">${c.steps.map(step => `<div class="check-row">${icon(step.ok ? 'CircleCheck' : 'CircleAlert', 16)}<strong>${esc(step.name)}</strong><span>${esc(step.summary || (step.ok ? t('checks.passed') : t('checks.failed')))}${step.duration_s ? ` · ${t('common.seconds', { n: Math.round(step.duration_s) })}` : ''}</span></div>`).join('')}</div>
    ${related.length ? `<h4>${t('checks.related')} <span class="count-pill">${related.length}</span></h4>${failureList(related)}` : ''}
    ${unverified.length ? `<h4>${t('checks.unverified')} <span class="count-pill">${unverified.length}</span></h4>${c.baseline_reason ? `<div class="check-infra">${esc(c.baseline_reason)}</div>` : ''}${failureList(unverified)}` : ''}
    ${pre.length ? `<h4>${t('checks.preExisting')} <span class="count-pill">${pre.length}</span></h4>${failureList(pre)}` : ''}
    ${c.warnings.length ? `<ul class="check-warnings">${c.warnings.map(w => `<li>${esc(w)}</li>`).join('')}</ul>` : ''}
  </div>`;
}
function jobsView(): string {
  const jobs = [...dashboard!.jobs].reverse();
  const job = jobs.find(item => item.id === selectedJob) ?? jobs[0];
  if (job && !selectedJob) selectedJob = job.id;
  const c = dashboard!.config;
  return `<div class="page"><div class="page-heading"><div><span class="eyebrow">${t('jobs.eyebrow')}</span><h1>${t('nav.jobs')}</h1><p>${t('jobs.note')}</p></div></div>
  <div class="jobs-grid"><section class="job-list-card"><div class="card-title">${t('jobs.history')} <span class="count-pill">${jobs.length}</span></div>${jobs.length ? jobs.map(item => `<div class="job-row ${selectedJob === item.id ? 'chosen' : ''}" data-job="${esc(item.id)}"><span class="job-status-dot ${statusClass(item.status)}"></span><div><button type="button" class="job-select"><strong>${esc(item.issue_id)}</strong><small>${esc(item.title)}</small></button>${progressMarkup(item)}</div>${(() => { const live = item.status === 'done' ? mrLive(item) : null; return live ? `<span class="badge ${live.tone}">${esc(live.open && live.tone === 'success' ? t('issue.readyToMerge') : live.open ? `MR !${item.mr_iid}` : live.text)}</span>` : `<span class="badge ${statusClass(item.status)}">${esc(statusLabel(item.status))}</span>`; })()}</div>`).join('') : `<div class="empty-list">${icon('Terminal', 30)}<h3>${t('jobs.empty')}</h3><p>${t('jobs.emptyNote')}</p></div>`}</section>
  <section class="job-detail-card">${job ? `<div class="job-detail-header"><div><span class="eyebrow">${esc(job.issue_id)} · ${esc(job.branch)}</span><h2>${esc((() => { const live = job.status === 'done' ? mrLive(job) : null; return live?.open ? (live.tone === 'success' ? t('mr.readyToMerge') : `MR !${job.mr_iid}: ${live.text}`) : live ? live.text : statusLabel(job.status); })())}</h2>${progressMarkup(job)}<p>${esc(job.message)}</p><div class="round-chip">${esc(t('jobs.rounds', { fix: job.fix_round, maxFix: c.flow.max_fix_rounds, review: job.review_round, maxReview: c.flow.max_review_rounds, ci: job.ci_round, maxCi: c.flow.max_ci_rounds }))}${job.diff_lines ? esc(t('jobs.lines', { n: job.diff_lines })) : ''}</div></div>${(ACTIVE_STATUSES.has(job.status) && job.status !== 'stopping') || job.status === 'waiting_limit' || job.status === 'base_broken' ? `<button class="secondary-button" data-action="stop" data-id="${esc(job.id)}">${icon('Pause', 16)} ${t('jobs.stop')}</button>` : ''}</div>
  ${job.stop_reason && job.status !== 'done' ? `<div class="stop-reason"><div>${icon('CircleAlert', 20)}<span><strong>${esc(stopReasonLabel(job.stop_reason))}</strong><small>${esc(job.message)}</small></span></div>${ACKNOWLEDGEABLE.has(job.stop_reason) && ['needs_attention', 'stopped'].includes(job.status) ? `<button data-action="ack-continue" data-id="${esc(job.id)}" data-reason="${esc(job.stop_reason)}">${job.stop_reason === 'split_proposed' ? t('jobs.continueWhole') : t('jobs.approveContinue')} ${icon('ArrowRight', 16)}</button>` : ''}${job.stop_reason === 'profile_approval' && dashboard?.profile_approval && ['needs_attention', 'stopped'].includes(job.status) ? `<button data-action="approve-profile" data-digest="${esc(dashboard.profile_approval.digest)}" data-id="${esc(job.id)}">${t('profile.approveContinue')} ${icon('ArrowRight', 16)}</button>` : ''}</div>` : ''}
  <div class="job-facts"><div><small>${t('jobs.sourceBranch')}</small><strong>${esc(job.branch)}</strong></div><div><small>${t('detail.targetBranch')}</small><strong>${esc(job.base_branch)}</strong></div><div><small>${t('jobs.pipeline')}</small><strong>${job.pipeline ? `<a href="${esc(job.pipeline.web_url)}" target="_blank" rel="noopener noreferrer">#${job.pipeline.id} ${esc(job.pipeline.status)}</a>` : esc(job.ci_status || t('jobs.pending'))}</strong></div><div><small>${t('jobs.lastCommit')}</small><strong>${esc(job.commits.at(-1)?.slice(0, 8) ?? '-')}</strong></div></div>
  ${job.mr_url ? `<a class="mr-link" href="${esc(job.mr_url)}" target="_blank" rel="noopener noreferrer">${icon('GitMerge', 18)} MR !${esc(job.mr_iid)}${(() => { const live = mrLive(job); return live ? ` <span class="badge ${live.tone}">${esc(live.text)}</span>` : ''; })()} ${icon('ExternalLink', 16)}</a>` : ''}
  ${job.pipeline?.failed_jobs.length ? `<div class="failed-jobs">${job.pipeline.failed_jobs.map(f => `<a href="${esc(f.web_url)}" target="_blank" rel="noopener noreferrer">${icon('CircleAlert', 14)} ${esc(f.name)} <em>${esc(f.stage)}</em></a>`).join('')}</div>` : ''}
  ${job.status === 'awaiting_approval' ? `<div class="approval-box"><div class="approval-head">${icon('GitMerge', 20)}<div><strong>${job.mr_iid ? t('jobs.approvalUpdate') : t('jobs.approvalOpen')}</strong><small>${esc(t('jobs.approvalReady'))} <code>${esc(job.worktree)}</code> · ${t('jobs.approvalTarget')} <code>${esc(job.base_branch)}</code> · ${esc(t('jobs.lineCount', { n: job.diff_lines }))}</small></div></div>
    <div class="approval-title">${esc(job.report?.commit_title ?? '')}</div>
    ${job.approval_notes?.length ? `<ul class="approval-notes">${job.approval_notes.map(n => `<li>${icon('CircleAlert', 14)} ${esc(n)}</li>`).join('')}</ul>` : ''}
    ${job.report?.files.length ? `<ul class="approval-files">${job.report.files.map(f => `<li>${esc(f)}</li>`).join('')}</ul>` : ''}
    <div class="approval-actions"><button class="primary-button" data-action="approve-mr" data-id="${esc(job.id)}">${icon('Check', 16)} ${t('jobs.approveSend')}</button></div></div>` : ''}
  ${job.status === 'needs_attention' ? adviceBox(job) : ''}
  ${['awaiting_approval', 'stopped', 'done'].includes(job.status) ? `<div class="rework-box"><label>${t('jobs.reworkLabel')}<textarea id="rework-${esc(job.id)}" rows="3" placeholder="${esc(t('jobs.reworkPlaceholder'))}"></textarea></label><button class="secondary-button" data-action="rework" data-id="${esc(job.id)}">${icon('RefreshCw', 16)} ${t('jobs.reworkStart')}</button></div>` : ''}
  ${job.status === 'needs_attention' ? `<details class="custom-rework"><summary>${t('jobs.reworkWrite')}</summary><div class="rework-box"><label>${t('jobs.reworkLabel')}<textarea id="rework-${esc(job.id)}" rows="3" placeholder="${esc(t('jobs.reworkPlaceholder'))}"></textarea></label><button class="secondary-button" data-action="rework" data-id="${esc(job.id)}">${icon('RefreshCw', 16)} ${t('jobs.reworkStart')}</button></div></details>` : ''}
  ${['needs_attention', 'stopped', 'waiting_limit', 'base_broken'].includes(job.status) ? `<button class="secondary-button retry-button" data-action="retry-job" data-id="${esc(job.id)}">${icon('Play', 16)} ${job.status === 'waiting_limit' ? t('jobs.tryNow') : job.status === 'base_broken' ? t('jobs.syncBase') : t('jobs.resume')}</button>` : ''}
  ${CLOSABLE.has(job.status) ? `<button class="secondary-button close-job-button" data-action="close-job" data-id="${esc(job.id)}">${icon('CircleX', 16)} ${t('jobs.close')}</button>` : ''}
  ${checksPanel(job)}
  ${job.bench ? `<div class="check-section"><div class="check-section-head">${icon(job.bench.rc === 0 ? 'CircleCheck' : 'CircleAlert', 18)}<h3>${t('jobs.benchTitle')}</h3><span>${job.bench.rc === 0 ? t('jobs.benchOk') : job.bench.rc === 1 ? t('jobs.benchRegression') : t('jobs.benchIncomplete')} · ${esc(t('jobs.benchBase', { sha: job.bench.base_sha.slice(0, 8) }))} · ${esc(job.bench.pack)}</span></div><pre class="bench-summary">${esc(job.bench.summary || job.bench.after_dir)}</pre></div>` : ''}
  <div class="log-heading"><h3>${t('jobs.log')}</h3><span>${esc(t('jobs.logCount', { n: job.logs.length }))}</span></div><div class="terminal-output">${job.logs.length ? job.logs.map(line => `<div class="log-line">${esc(line)}</div>`).join('') : `<span class="log-placeholder">${t('jobs.logEmpty')}</span>`}</div>` : `<div class="empty-detail"><div class="empty-icon">${icon('Terminal', 28)}</div><h3>${t('jobs.select')}</h3></div>`}</section></div></div>`;
}
const TRACKER_KINDS: Record<string, string> = { youtrack: 'YouTrack', jira_cloud: 'Jira Cloud', jira_dc: 'Jira Data Center' };
const HOST_KINDS: Record<string, string> = { gitlab: 'GitLab', github: 'GitHub' };
// Liste olarak okunan alanlar (virgülle ayrılmış).
const ARG_FIELDS = new Set(['agent.backends.gemini.extra_args', 'agent.backends.opencode.extra_args']);
const LIST_FIELDS = new Set(['tracker.eligible_types', 'tracker.keep_open_issues', 'tracker.states.closed', 'host.reviewers', 'host.assignees', 'flow.magnet_stop_globs']);
// Tür seçici: seçenekler sağlayıcı ekledikçe büyür; seçilen türün alt alanları gösterilir.
function kindSelect(name: 'tracker.kind' | 'host.kind', kinds: Record<string, string>, value: string): string {
  return `<label>${t('settings.kind')}<select name="${name}" data-kind-select="${name.split('.')[0]}">${Object.entries(kinds).map(([key, label]) => `<option value="${key}" ${key === value ? 'selected' : ''}>${esc(label)}</option>`).join('')}</select></label>`;
}
function jiraQuery(c: Config, kind: string): string {
  const value = c.tracker.kind === kind ? c.tracker.query ?? '' : '';
  return `<label>${t('tracker.jql')}<input name="tracker.query" value="${esc(value)}" placeholder="assignee = currentUser() AND statusCategory != Done" /><small>${t('tracker.jqlHint')}</small></label>`;
}
function kindPanel(group: 'tracker' | 'host', kind: string, current: string, body: string): string {
  return `<div class="kind-panel" data-kind-group="${group}" data-kind="${kind}" ${kind === current ? '' : 'hidden'}>${body}</div>`;
}
function numberField(name: string, label: string, value: number, min = 0, step = 1, hint = ''): string {
  return `<label>${esc(label)}<input name="${name}" type="number" min="${min}" step="${step}" value="${value}" />${hint ? `<small>${esc(hint)}</small>` : ''}</label>`;
}
function toggle(name: string, title: string, hint: string, checked: boolean, disabled = false): string {
  return `<label class="toggle-row ${disabled ? 'disabled' : ''}"><span><strong>${esc(title)}</strong><small>${esc(hint)}</small></span><input name="${name}" type="checkbox" ${checked ? 'checked' : ''} ${disabled ? 'disabled' : ''} /></label>`;
}
// Uyku engeli: platform desteklemiyorsa (B2 platform_capabilities) seçenek kapalı gösterilir, kayıtlı değer korunur.
function keepAwakeToggle(c: Config): string {
  const unsupported = platform !== null && !platform.sleep_inhibit;
  const hint = unsupported ? `${t('auto.keepAwakeUnsupported')}. ${t('auto.keepAwakeHint')}` : t('auto.keepAwakeHint');
  return toggle('flow.keep_awake', t('auto.keepAwake'), hint, c.flow.keep_awake && !unsupported, unsupported);
}
function example(value: string): string { return esc(t('local.examplePrefix', { value })); }
// Ajan başına kum havuzu durumu (kayıtlı ayara göre); seçili ajan vurgulanır.
function sandboxStatus(c: Config): string {
  const rows: [string, string, string][] = [
    ['claude', 'Claude', t('sandbox.claude')],
    ['codex', 'Codex', t('sandbox.codex', { mode: c.agent.backends.codex.sandbox ?? 'workspace-write' })],
    ['gemini', 'Gemini CLI', (c.agent.backends.gemini?.sandbox ?? true) ? t('sandbox.geminiOn') : t('sandbox.geminiOff')],
    ['opencode', 'opencode', t('sandbox.opencode')],
  ];
  return `<div class="sandbox-status"><strong>${t('sandbox.title')}</strong>${rows.map(([id, name, text]) => `<small class="${c.agent.backend === id ? 'selected' : ''}"><b>${esc(name)}</b> · ${esc(text)}</small>`).join('')}</div>`;
}
// Gemini CLI ve opencode alanları: yalnız o ajan seçiliyken görünür.
function agentCliPanels(c: Config): string {
  const gemini = c.agent.backends.gemini ?? { path: 'gemini', model: '', extra_args: [], timeout_minutes: 0, sandbox: true };
  const opencode = c.agent.backends.opencode ?? { path: 'opencode', model: '', agent: '', extra_args: [], timeout_minutes: 0 };
  const others = (c.agent.fallback ?? []).filter(b => b !== 'claude').join(', ');
  const hidden = (kind: string) => c.agent.backend === kind ? '' : 'hidden';
  return `<div class="kind-panel" data-kind-group="agent" data-kind="gemini" ${hidden('gemini')}>
    <div class="form-row"><label>${t('local.geminiPath')}<input name="agent.backends.gemini.path" value="${esc(gemini.path)}" /></label><label>${t('local.geminiModel')}<input name="agent.backends.gemini.model" value="${esc(gemini.model)}" placeholder="${esc(t('local.cliDefault'))}" /></label></div>
    <div class="form-row"><label>${t('local.extraArgs')}<input name="agent.backends.gemini.extra_args" value="${esc(gemini.extra_args.join(' '))}" placeholder="${example('--include-directories ../shared')}" /></label>${numberField('agent.backends.gemini.timeout_minutes', t('local.geminiTimeout'), gemini.timeout_minutes, 0)}</div>
    ${toggle('agent.backends.gemini.sandbox', t('local.geminiSandbox'), t('local.geminiSandboxHint'), gemini.sandbox ?? true)}
    ${(gemini.sandbox ?? true) ? '' : `<p class="warn-note">${t('local.geminiSandboxOff')}</p>`}
    <p>${t('local.geminiNote')}</p></div>
  <div class="kind-panel" data-kind-group="agent" data-kind="opencode" ${hidden('opencode')}>
    <div class="form-row"><label>${t('local.opencodePath')}<input name="agent.backends.opencode.path" value="${esc(opencode.path)}" /></label><label>${t('local.opencodeModel')}<input name="agent.backends.opencode.model" value="${esc(opencode.model)}" placeholder="${esc(t('local.opencodeModelPlaceholder'))}" /></label></div>
    <div class="form-row"><label>${t('local.opencodeAgent')}<input name="agent.backends.opencode.agent" value="${esc(opencode.agent)}" placeholder="${esc(t('local.opencodeAgentPlaceholder'))}" /></label><label>${t('local.extraArgs')}<input name="agent.backends.opencode.extra_args" value="${esc(opencode.extra_args.join(' '))}" placeholder="${example('--thinking')}" /></label>${numberField('agent.backends.opencode.timeout_minutes', t('local.opencodeTimeout'), opencode.timeout_minutes, 0)}</div>
    <p class="warn-note">${t('local.opencodeNoSandbox')}</p>
    <p>${t('local.opencodeNote')}</p></div>
  ${sandboxStatus(c)}
  <label>${t('local.otherFallback')}<input name="agent.fallback.others" value="${esc(others)}" placeholder="${example('codex, gemini')}" /><small>${t('local.otherFallbackHint')}</small></label>`;
}
// Bağlantı denetimi satırı: Rust satır adını Türkçe gönderir; `code` alanına göre güncel dile çevrilir.
function checkText(check: CheckResult): { name: string; detail: string } {
  const name = check.name;
  const hostMatch = name.match(/^(.*) (MR|PR) (?:okuma)$/);
  const translated: Record<string, () => string> = {
    profile: () => t('check.profile'),
    tracker_fields: () => t('check.trackerFields', { tracker: name.split(' ')[0] }),
    tracker_search: () => t('check.trackerSearch'),
    host_read: () => hostMatch ? t('check.hostRead', { host: hostMatch[1], abbr: hostMatch[2] }) : name,
    host_users: () => t('check.hostUsers', { host: name.replace(/ kullanıcılar$/, '') }),
    host_merge: () => t('check.hostMerge'),
    review_rounds: () => t('check.reviewRounds'),
    visual_account: () => t('check.visualAccount'),
    check_script: () => t('check.checkScript'),
  };
  const detailRead = check.detail.match(/^(MR|PR) listesi okunuyor · oluşturma yetkisi ilk kullanımda sınanır$/);
  const ytFields = check.detail.match(/^(\S+) · State alanı okunuyor$/);
  const detail = detailRead ? t('checkDetail.hostRead', { abbr: detailRead[1] })
    : ytFields ? t('checkDetail.ytFields', { id: ytFields[1] })
    : fromTurkish(check.detail, 'checkDetail.');
  return { name: translated[check.code ?? '']?.() ?? name, detail };
}
function checkRows(list: CheckResult[]): string {
  return `<div class="checks">${list.map(check => { const text = checkText(check); return `<div class="check-row">${icon(check.ok ? 'CircleCheck' : 'CircleAlert', 18)}<strong>${esc(text.name)}</strong><span>${esc(text.detail)}</span></div>`; }).join('')}</div>`;
}
function localeSelect(id: string, value: Locale): string {
  return `<select id="${id}" data-locale-select><option value="tr" ${value === 'tr' ? 'selected' : ''}>Türkçe</option><option value="en" ${value === 'en' ? 'selected' : ''}>English</option></select>`;
}
function settingsView(): string {
  const c = dashboard!.config;
  const tokenPlaceholder = (has: boolean) => esc(has ? t('settings.tokenSavedPlaceholder') : t('settings.tokenPlaceholder'));
  return `<div class="page settings-page"><div class="page-heading"><div><span class="eyebrow">${t('settings.eyebrow')}</span><h1>${t('nav.settings')}</h1><p>${t('settings.note')}</p></div><div class="settings-actions"><label class="locale-picker">${t('settings.language')} ${localeSelect('settings-locale', locale())}</label><button class="secondary-button" type="button" data-action="open-wizard">${icon('Settings', 16)} ${t('settings.openWizard')}</button></div></div>
  <form id="settings-form"><div class="settings-grid"><section class="settings-card"><div class="settings-card-head"><div class="settings-icon purple">${icon('LayoutDashboard', 20)}</div><div><h2>${t('tracker.title')}</h2><p>${t('tracker.subtitle')}</p></div>${tokenPill(dashboard!.has_tracker_token)}</div>
    ${kindSelect('tracker.kind', TRACKER_KINDS, c.tracker.kind)}
    <label>${t('settings.serverUrl')}<input name="tracker.url" type="url" required value="${esc(c.tracker.url)}" placeholder="https://youtrack.example.com" /></label>
    <label>${t('tracker.token')}<input name="tracker_token" type="password" autocomplete="off" placeholder="${tokenPlaceholder(dashboard!.has_tracker_token)}" /></label>
    <div class="form-row"><label>${t('tracker.project')}<input name="tracker.project" required value="${esc(c.tracker.project)}" placeholder="ABC" /></label><label>${t('tracker.eligible')}<input name="tracker.eligible_types" value="${esc(c.tracker.eligible_types.join(', '))}" placeholder="Bug, Feature, Task, Improvement" /></label></div>
    ${kindPanel('tracker', 'youtrack', c.tracker.kind, `<label>${t('tracker.ytQuery')}<input name="tracker.query" value="${esc(c.tracker.kind === 'youtrack' ? c.tracker.query ?? 'for: me' : 'for: me')}" placeholder="for: me" /><small>${t('tracker.ytQueryHint')}</small></label>`)}
    ${kindPanel('tracker', 'jira_cloud', c.tracker.kind, `<label>${t('tracker.email')}<input name="tracker.email" type="email" value="${esc(c.tracker.email ?? '')}" placeholder="${esc(t('local.emailPlaceholder'))}" /><small>${t('tracker.emailHint')}</small></label>${jiraQuery(c, 'jira_cloud')}`)}
    ${kindPanel('tracker', 'jira_dc', c.tracker.kind, `${jiraQuery(c, 'jira_dc')}<small>${t('tracker.patHint')}</small>`)}
    <div class="form-row"><label>${t('tracker.start')}<input name="tracker.states.start" value="${esc(c.tracker.states.start)}" placeholder="In Progress" /><small>${t('tracker.startHint')}</small></label><label>${t('tracker.done')}<input name="tracker.states.done" value="${esc(c.tracker.states.done)}" placeholder="Done" /><small>${t('tracker.doneHint')}</small></label></div>
    <div class="form-row"><label>${t('tracker.keepOpen')}<input name="tracker.keep_open_issues" value="${esc((c.tracker.keep_open_issues ?? []).join(', '))}" placeholder="ABC-780" /><small>${t('tracker.keepOpenHint')}</small></label><label>${t('tracker.reopen')}<input name="tracker.states.reopen" value="${esc(c.tracker.states.reopen ?? 'Open')}" placeholder="Open" /><small>${t('tracker.reopenHint')}</small></label></div>
    <label>${t('tracker.closed')}<input name="tracker.states.closed" value="${esc((c.tracker.states.closed ?? []).join(', '))}" placeholder="Done, In Review, Fixed, Resolved, Closed, Testing" /><small>${t('tracker.closedHint')}</small></label></section>
  <section class="settings-card"><div class="settings-card-head"><div class="settings-icon orange">${icon('GitMerge', 20)}</div><div><h2>${t('host.title')}</h2><p>${t('host.subtitle')}</p></div>${tokenPill(dashboard!.has_host_token)}</div>
    ${kindSelect('host.kind', HOST_KINDS, c.host.kind)}
    <label>${t('settings.serverUrl')}<input name="host.url" type="url" value="${esc(c.host.url)}" placeholder="https://gitlab.example.com" /><small>${t('host.urlHint')}</small></label>
    <label>${t('host.token')}<input name="host_token" type="password" autocomplete="off" placeholder="${tokenPlaceholder(dashboard!.has_host_token)}" /></label>
    ${kindPanel('host', 'gitlab', c.host.kind, `<label>${t('host.glRepo')}<input name="host.repo" required value="${esc(c.host.repo)}" placeholder="group/project" /></label>
    <div class="form-row"><label>${t('host.glReviewers')}<input name="host.reviewers" required value="${esc(c.host.reviewers.join(', '))}" placeholder="3" /></label><label>${t('host.glAssignees')}<input name="host.assignees" required value="${esc(c.host.assignees.join(', '))}" placeholder="10" /></label></div>
    <small>${t('host.glHint')}</small>`)}
    ${kindPanel('host', 'github', c.host.kind, `<label>${t('host.ghRepo')}<input name="host.repo" value="${esc(c.host.repo)}" placeholder="owner/repo" /></label>
    <div class="form-row"><label>${t('host.ghReviewers')}<input name="host.reviewers" value="${esc(c.host.reviewers.join(', '))}" placeholder="${esc(t('host.ghReviewersPlaceholder'))}" /></label><label>${t('host.ghAssignees')}<input name="host.assignees" value="${esc(c.host.assignees.join(', '))}" placeholder="${esc(t('host.ghAssigneesPlaceholder'))}" /></label></div>
    <small>${t('host.ghHint')}</small>`)}
    ${toggle('flow.require_mr_approval', t('host.requireApproval'), t('host.requireApprovalHint'), c.flow.require_mr_approval)}
    ${toggle('flow.auto_approve', t('host.autoApprove'), t('host.autoApproveHint'), c.flow.auto_approve ?? false)}
    ${toggle('host.squash', t('host.squash'), t('host.squashHint'), c.host.squash)}
    ${toggle('host.delete_source_branch', t('host.deleteBranch'), t('host.deleteBranchHint'), c.host.delete_source_branch)}
    ${numberField('flow.pipeline_wait_minutes', t('host.pipelineWait'), c.flow.pipeline_wait_minutes, 5)}
    ${numberField('flow.max_ci_rounds', t('host.maxCi'), c.flow.max_ci_rounds, 0, 1, t('host.maxCiHint'))}</section>
  <section class="settings-card"><div class="settings-card-head"><div class="settings-icon blue">${icon('GitBranch', 20)}</div><div><h2>${t('local.title')}</h2><p>${t('local.subtitle')}</p></div></div>
    <label>${t('local.repo')}<input name="workspace.repo_path" required value="${esc(c.workspace.repo_path)}" placeholder="${esc(t('local.repoPlaceholder'))}" /></label>
    <label>${t('local.worktree')}<input name="workspace.workspace_root" required value="${esc(c.workspace.workspace_root)}" placeholder="${esc(t('local.worktreePlaceholder'))}" /></label>
    <label>${t('local.profile')}<input name="profile_path" value="${esc(c.profile_path ?? '')}" placeholder="${esc(t('local.profilePlaceholder'))}" /><small>${t('local.profileHint')}</small></label>
    <div class="form-row"><label>${t('local.baseBranch')}<input name="workspace.base_branch" required value="${esc(c.workspace.base_branch)}" /></label><label>${t('local.claudePath')}<input name="agent.backends.claude.path" required value="${esc(c.agent.backends.claude.path)}" /></label></div>
    <div class="form-row"><label>${t('local.agent')}<select name="agent.backend" data-kind-select="agent"><option value="claude" ${(c.agent.backend ?? 'claude') === 'claude' ? 'selected' : ''}>Claude</option><option value="codex" ${c.agent.backend === 'codex' ? 'selected' : ''}>Codex</option><option value="gemini" ${c.agent.backend === 'gemini' ? 'selected' : ''}>Gemini CLI</option><option value="opencode" ${c.agent.backend === 'opencode' ? 'selected' : ''}>opencode</option></select></label><label>${t('local.codexPath')}<input name="agent.backends.codex.path" value="${esc(c.agent.backends.codex.path ?? 'codex')}" /></label></div>
    <div class="form-row"><label>${t('local.codexModel')}<input name="agent.backends.codex.model" value="${esc(c.agent.backends.codex.model ?? 'gpt-6.1-sol')}" /></label><label>${t('local.codexReviewModel')}<input name="agent.backends.codex.review_model" value="${esc(c.agent.backends.codex.review_model ?? 'gpt-6-astra')}" /></label></div>
    <div class="form-row"><label>${t('local.codexEffort')}<input name="agent.backends.codex.effort" value="${esc(c.agent.backends.codex.effort ?? 'high')}" /></label><label>${t('local.codexSandbox')}<select name="agent.backends.codex.sandbox"><option value="workspace-write" ${(c.agent.backends.codex.sandbox ?? 'workspace-write') === 'workspace-write' ? 'selected' : ''}>workspace-write</option><option value="read-only" ${c.agent.backends.codex.sandbox === 'read-only' ? 'selected' : ''}>read-only</option></select></label></div>
    ${toggle('agent.fallback.claude', t('local.fallbackClaude'), t('local.fallbackClaudeHint'), (c.agent.fallback ?? []).includes('claude'))}
    ${agentCliPanels(c)}
    <p>${t('local.codexNote')}</p>
    <div class="form-row"><label>${t('local.authorName')}<input name="workspace.author_name" required value="${esc(c.workspace.author_name)}" placeholder="${esc(t('local.authorNamePlaceholder'))}" /></label><label>${t('local.authorEmail')}<input name="workspace.author_email" type="email" required value="${esc(c.workspace.author_email)}" placeholder="${esc(t('local.emailPlaceholder'))}" /></label></div>
    <label>${t('local.nodeDir')}<input name="workspace.node_bin_dir" value="${esc(c.workspace.node_bin_dir)}" placeholder="${esc(t('local.nodeDirPlaceholder'))}" /><small>${t('local.nodeDirHint')}</small></label>
    <div class="form-row">${numberField('agent.max_turns', t('local.maxTurns'), c.agent.max_turns, 10)}${numberField('agent.timeout_minutes', t('local.agentTimeout'), c.agent.timeout_minutes, 5)}</div>
    <div class="form-row">${numberField('agent.backends.claude.max_budget_usd', t('local.claudeBudget'), c.agent.backends.claude.max_budget_usd, 0, 0.5)}<label>${t('local.codingModel')}<input name="agent.backends.claude.model" value="${esc(c.agent.backends.claude.model)}" placeholder="${esc(t('local.cliDefault'))}" /></label><label>${t('local.reviewModel')}<input name="agent.backends.claude.review_model" value="${esc(c.agent.backends.claude.review_model)}" placeholder="${esc(t('local.reviewModelPlaceholder'))}" /></label></div>
    ${toggle('agent.backends.claude.orchestrate', t('local.orchestrate'), t('local.orchestrateHint'), c.agent.backends.claude.orchestrate)}
    <div class="form-row"><label>${t('local.orchestratorModel')}<input name="agent.backends.claude.orchestrator_model" value="${esc(c.agent.backends.claude.orchestrator_model)}" /></label><label>${t('local.implementerModel')}<input name="agent.backends.claude.implementer_model" value="${esc(c.agent.backends.claude.implementer_model)}" /></label><label>${t('local.helperModel')}<input name="agent.backends.claude.helper_model" value="${esc(c.agent.backends.claude.helper_model)}" /></label></div>
    <label>${t('local.claudeDir')}<input name="agent.backends.claude.config_dir" value="${esc(c.agent.backends.claude.config_dir ?? '')}" placeholder="${esc(t('local.claudeDirPlaceholder'))}" /><small>${esc(t('local.claudeDirHint', { command: '\u0000' })).replace('\u0000', '<code>CLAUDE_CONFIG_DIR=... claude</code>')}</small></label></section>
  <section class="settings-card"><div class="settings-card-head"><div class="settings-icon green">${icon('ShieldCheck', 20)}</div><div><h2>${t('auto.title')}</h2><p>${t('auto.subtitle')}</p></div></div>
    <label>${t('auto.checkScript')}<input name="workspace.check_script" value="${esc(c.workspace.check_script)}" placeholder="${esc(t('auto.checkScriptPlaceholder'))}" /><small>${t('auto.checkScriptHint')}</small></label>
    <label>${t('auto.testCommand')}<input name="workspace.test_command" value="${esc(c.workspace.test_command)}" placeholder="${esc(t('auto.testCommandPlaceholder'))}" /></label>
    <label>${t('auto.visualEnv')}<input name="workspace.visual_env_file" value="${esc(c.workspace.visual_env_file)}" placeholder="${esc(t('auto.visualEnvPlaceholder'))}" /><small>${t('auto.visualEnvHint')}</small></label>
    <div class="form-row">${numberField('flow.max_fix_rounds', t('auto.maxFix'), c.flow.max_fix_rounds, 0)}${numberField('flow.max_review_rounds', t('auto.maxReview'), c.flow.max_review_rounds, 0)}</div>
    <div class="form-row">${numberField('flow.max_diff_lines', t('auto.maxDiff'), c.flow.max_diff_lines, 0)}${numberField('flow.check_timeout_minutes', t('auto.checkTimeout'), c.flow.check_timeout_minutes, 5, 1, t('auto.checkTimeoutHint'))}</div>
    <div class="form-row">${numberField('flow.split_guard_lines', t('auto.splitGuard'), c.flow.split_guard_lines ?? 1500, 0)}</div>
    ${toggle('flow.contract_drift_check', t('auto.contractDrift'), t('auto.contractDriftHint'), c.flow.contract_drift_check ?? true)}
    ${toggle('flow.allow_unverified_unchanged_tree', t('auto.allowUnverified'), t('auto.allowUnverifiedHint'), c.flow.allow_unverified_unchanged_tree ?? false)}
    ${toggle('flow.ci_retry_infra_only', t('auto.ciRetryInfra'), t('auto.ciRetryInfraHint'), c.flow.ci_retry_infra_only ?? true)}
    ${toggle('flow.base_sync_on_conflict_only', t('auto.baseSync'), t('auto.baseSyncHint'), c.flow.base_sync_on_conflict_only ?? true)}
    ${toggle('flow.large_diff_stops', t('auto.largeDiffStops'), t('auto.largeDiffStopsHint'), c.flow.large_diff_stops)}
    ${toggle('flow.magnet_small_ok', t('auto.magnetSmall'), t('auto.magnetSmallHint'), c.flow.magnet_small_ok ?? false)}
    <div class="form-row">${numberField('flow.magnet_small_lines', t('auto.magnetSmallLines'), c.flow.magnet_small_lines ?? 10, 0)}</div>
    <label>${t('auto.magnetGlobs')}<input name="flow.magnet_stop_globs" value="${esc(c.flow.magnet_stop_globs.join(', '))}" /><small>${t('auto.magnetGlobsHint')}</small></label>
    <label>${t('auto.pollSeconds')}<input name="flow.poll_seconds" type="number" min="30" value="${c.flow.poll_seconds}" /></label>
    ${toggle('flow.auto_start', t('auto.autoStart'), t('auto.autoStartHint'), c.flow.auto_start)}
    ${toggle('flow.bench_enabled', t('auto.bench'), t('auto.benchHint'), c.flow.bench_enabled)}
    ${toggle('flow.auto_resume', t('auto.autoResume'), t('auto.autoResumeHint'), c.flow.auto_resume)}
    ${keepAwakeToggle(c)}
    ${toggle('flow.cleanup_enabled', t('auto.cleanup'), t('auto.cleanupHint'), c.flow.cleanup_enabled ?? true)}
    ${cleanupPanel()}</section></div>
  ${checks.length ? checkRows(checks) : ''}
  <div class="settings-footer"><p>${icon('ShieldCheck', 16)} ${t('settings.footerNote')}</p><div class="settings-actions"><button class="secondary-button" type="button" data-action="check-connections" ${busy ? 'disabled' : ''}>${icon('Activity', 16)} ${t('settings.verify')}</button><button class="primary-button" type="submit" ${busy ? 'disabled' : ''}>${icon('Save', 16)} ${t('settings.save')}</button></div></div></form></div>`;
}
function cleanupPanel(): string {
  const s = dashboard?.last_cleanup;
  const gb = (bytes: number) => `${(bytes / 1073741824).toFixed(2)} GB`;
  const list = (items: string[]) => items.length ? esc(items.join(', ')) : t('common.none');
  const summary = s ? `<small>${esc(t('cleanup.summary', { label: s.dry_run ? t('cleanup.preview') : t('cleanup.last'), when: new Date(s.at).toLocaleString(dateLocale()), worktrees: s.worktrees.length, branches: s.branches.length, stacks: s.stacks.length, dirs: s.dirs.length, files: s.check_files, size: gb(s.bytes) }))}</small>
    <details><summary>${t('cleanup.details')}</summary><small>${t('cleanup.worktrees')}: ${list(s.worktrees)}<br>${t('cleanup.stacks')}: ${list(s.stacks)}<br>${t('cleanup.dirs')}: ${list(s.dirs)}<br>${t('cleanup.patches')}: ${list(s.patches)}<br>${t('cleanup.kept')}: ${list(s.kept)}${s.errors.length ? `<br>${t('cleanup.errors')}: ${list(s.errors)}` : ''}</small></details>` : `<small>${t('cleanup.never')}</small>`;
  return `<div class="cleanup-panel"><strong>${t('cleanup.title')}</strong>${summary}<div class="settings-actions"><button class="secondary-button" type="button" data-action="cleanup-preview" ${busy ? 'disabled' : ''}>${t('cleanup.previewButton')}</button><button class="secondary-button" type="button" data-action="cleanup-run" ${busy ? 'disabled' : ''}>${t('cleanup.run')}</button></div></div>`;
}
function render(): void {
  // Backend değişince önceki aboneliğin oranı gösterilmez; yeni kullanım hemen alınır.
  const backend = dashboard?.config.agent.backend;
  if (backend && backend !== usageBackend) { usage = null; usageBackend = backend; void loadUsage(); }
  // Çizim hatası önceki ekranı yerinde bırakır ve metni gösterir (beyaz ekran yerine).
  try {
    const widths = new Map<string, string>();
    root.querySelectorAll<HTMLElement>('[data-progress-job]').forEach(element => {
      const fill = element.querySelector<HTMLElement>('.job-progress-track > span');
      if (fill) widths.set(element.dataset.progressJob!, fill.style.width);
    });
    // Sihirbaz açıkken pano olayları formu yeniden kurmaz (yazılan alan ve imleç korunur); yalnız sihirbaz değişince çizilir.
    if (dashboard && wizardActive()) {
      if (!wizardNeedsRender() && root.querySelector('.wizard')) return;
      root.innerHTML = renderWizard(wizardHost);
      renderIcons();
      return;
    }
    root.innerHTML = dashboard ? shell(view === 'overview' ? overview() : view === 'jobs' ? jobsView() : settingsView()) : `<div class="loading-screen">${icon('LoaderCircle', 28)}<span>${t('app.loading')}</span></div>`;
    renderIcons();
    root.querySelectorAll<HTMLElement>('[data-progress-job]').forEach(element => {
      const fill = element.querySelector<HTMLElement>('.job-progress-track > span');
      const previous = widths.get(element.dataset.progressJob!);
      if (!fill || !previous || previous === fill.style.width) return;
      const next = fill.style.width;
      fill.style.width = previous;
      // Aynı işin yeni DOM düğümünde de geçiş başlangıcı korunur.
      void fill.offsetWidth;
      requestAnimationFrame(() => { fill.style.width = next; });
    });
  } catch (error) { showFatal(error, t('app.renderError')); }
}
function notify(message: string): void { toast = message; render(); window.setTimeout(() => { if (toast === message) { toast = ''; render(); } }, 5500); }
async function action<T>(fn: () => Promise<T>): Promise<T | undefined> {
  busy = true; render();
  try { return await fn(); }
  catch (error) { notify(String(error)); return undefined; }
  finally { busy = false; render(); }
}

root.addEventListener('click', async event => {
  const target = event.target as HTMLElement;
  const externalLink = target.closest<HTMLAnchorElement>('a[href]');
  if (externalLink && dashboard) {
    event.preventDefault();
    const href = externalLink.href;
    const allowed = [dashboard.config.tracker.url, dashboard.config.host.url].some(base => href.startsWith(`${base}/`));
    if (allowed) await action(() => openUrl(href));
    else notify(t('toast.linkBlocked'));
    return;
  }
  // Katlanır bölümün başlığına tıklama yalnız açar/kapatır; içindeki düğmeler (ör. kendi talimatım) çalışır.
  if (target.closest('details') && !target.closest('[data-action]')) return;
  if (wizardActive()) { await handleWizardClick(target, wizardHost); return; }
  const viewButton = target.closest<HTMLElement>('[data-view]');
  if (viewButton) { view = viewButton.dataset.view as typeof view; if (viewButton.dataset.job) selectedJob = viewButton.dataset.job; render(); return; }
  const issueButton = target.closest<HTMLElement>('[data-issue]');
  if (issueButton) { selectedIssue = issueButton.dataset.issue ?? ''; render(); return; }
  const jobButton = target.closest<HTMLElement>('[data-job]');
  if (jobButton) { selectedJob = jobButton.dataset.job ?? ''; render(); return; }
  const actionButton = target.closest<HTMLElement>('[data-action]');
  if (!actionButton) return;
  const name = actionButton.dataset.action;
  if (name === 'clear-toast') { toast = ''; render(); }
  if (name === 'open-wizard') { openWizard(wizardHost); render(); return; }
  if (name === 'refresh') { const result = await action(() => invoke<Dashboard>('sync_now')); if (result) { dashboard = result; if (!selectedIssue) selectedIssue = result.issues[0]?.id ?? ''; render(); } }
  if (name === 'start') { const issueId = actionButton.dataset.id ?? ''; const baseBranch = (document.getElementById(`target-${issueId}`) as HTMLInputElement | null)?.value ?? dashboard?.config.workspace.base_branch ?? ''; const result = await action(() => invoke<Dashboard>('start_issue', { issueId, baseBranch })); if (result) { dashboard = result; notify(t('toast.queued')); } }
  if (name === 'apply-advice') {
    const result = await action(() => invoke<Dashboard>('apply_advice', { jobId: actionButton.dataset.id, index: Number(actionButton.dataset.index) }));
    if (result) { dashboard = result; notify(t('toast.adviceApplied')); }
  }
  if (name === 'refresh-advice') { const result = await action(() => invoke<Dashboard>('advise_job', { jobId: actionButton.dataset.id })); if (result) { dashboard = result; render(); } }
  if (name === 'ask-advice') {
    const box = document.getElementById(`ask-${actionButton.dataset.id}`) as HTMLTextAreaElement | null;
    const question = box?.value.trim() ?? '';
    if (!question) { notify(t('toast.askEmpty')); return; }
    if (box) box.value = '';
    const result = await action(() => invoke<Dashboard>('ask_job', { jobId: actionButton.dataset.id, question }));
    if (result) { dashboard = result; render(); }
  }
  if (name === 'close-job') {
    // İki adımlı: ilk tıklama onay ister, ikincisi kapatır.
    if (actionButton.dataset.confirm !== '1') { actionButton.dataset.confirm = '1'; actionButton.textContent = t('jobs.closeConfirm'); return; }
    const result = await action(() => invoke<Dashboard>('close_job', { jobId: actionButton.dataset.id }));
    if (result) { dashboard = result; notify(t('toast.closed')); }
  }
  if (name === 'stop') { await action(() => invoke('stop_job', { jobId: actionButton.dataset.id })); }
  if (name === 'retry-job') { const result = await action(() => invoke<Dashboard>('retry_job', { jobId: actionButton.dataset.id, acknowledge: [] })); if (result) { dashboard = result; notify(t('toast.resumed')); } }
  if (name === 'approve-profile') {
    const approved = await action(() => invoke<Dashboard>('approve_profile', { digest: actionButton.dataset.digest ?? '' }));
    if (approved) {
      dashboard = approved;
      const jobId = actionButton.dataset.id;
      const resumed = jobId ? await action(() => invoke<Dashboard>('retry_job', { jobId, acknowledge: [] })) : null;
      if (resumed) dashboard = resumed;
      notify(t(resumed ? 'toast.resumed' : 'toast.profileApproved'));
    }
  }
  if (name === 'approve-mr') { const result = await action(() => invoke<Dashboard>('retry_job', { jobId: actionButton.dataset.id, acknowledge: ['mr_approval'] })); if (result) { dashboard = result; notify(t('toast.approved')); } }
  if (name === 'rework') { const text = (document.getElementById(`rework-${actionButton.dataset.id}`) as HTMLTextAreaElement | null)?.value ?? ''; if (!text.trim()) { notify(t('toast.reworkEmpty')); return; } const result = await action(() => invoke<Dashboard>('rework_job', { jobId: actionButton.dataset.id, instructions: text })); if (result) { dashboard = result; notify(t('toast.reworkStarted')); } }
  if (name === 'ack-continue') { const result = await action(() => invoke<Dashboard>('retry_job', { jobId: actionButton.dataset.id, acknowledge: [actionButton.dataset.reason] })); if (result) { dashboard = result; notify(t('toast.ackContinue')); } }
  if (name === 'check-log') { const text = await action(() => invoke<string>('get_check_log', { jobId: actionButton.dataset.id })); if (text) { toast = ''; showLog(text); } }
  if (name === 'cleanup-preview') { const result = await action(() => invoke<Dashboard>('cleanup_leftovers', { dryRun: true })); if (result) { dashboard = result; notify(t('toast.cleanupPreview')); } }
  if (name === 'cleanup-run') {
    // İki adımlı: ilk tıklama onay ister, ikincisi siler.
    if (actionButton.dataset.confirm !== '1') { actionButton.dataset.confirm = '1'; actionButton.textContent = t('toast.cleanupConfirm'); return; }
    const result = await action(() => invoke<Dashboard>('cleanup_leftovers', { dryRun: false }));
    if (result) { dashboard = result; notify(t('toast.cleanupDone')); }
  }
  if (name === 'check-connections') { const result = await action(() => invoke<CheckResult[]>('check_connections')); if (result) { checks = result; render(); } }
});

function showLog(text: string): void {
  document.querySelector('.log-modal')?.remove();
  const modal = document.createElement('div');
  modal.className = 'log-modal';
  modal.innerHTML = `<div class="log-modal-card"><div class="log-modal-head"><h3>${t('jobs.checkReport')}</h3><button class="icon-button" data-action="close-log">${icon('X', 16)}</button></div><pre>${esc(text)}</pre></div>`;
  // Pencere root'un dışında (body'de); root'taki tıklama dinleyicisine ulaşmaz, kapatmayı kendisi dinler.
  const close = () => { modal.remove(); document.removeEventListener('keydown', onKey); };
  const onKey = (event: KeyboardEvent) => { if (event.key === 'Escape') close(); };
  modal.addEventListener('click', event => {
    const target = event.target as HTMLElement;
    if (target === modal || target.closest('[data-action="close-log"]')) close();
  });
  document.addEventListener('keydown', onKey);
  document.body.appendChild(modal);
  renderIcons();
}

function parseList(value: FormDataEntryValue | null): string[] {
  return String(value ?? '').split(',').map(s => s.trim()).filter(Boolean);
}

root.addEventListener('input', event => { if (wizardActive()) handleWizardInput(event.target as HTMLElement, wizardHost); });

root.addEventListener('change', event => {
  const target = event.target as HTMLElement;
  if (wizardActive()) { handleWizardInput(target, wizardHost, true); return; }
  const localePicker = target.closest<HTMLSelectElement>('select[data-locale-select]');
  if (localePicker) { if (isLocale(localePicker.value)) void changeLocale(localePicker.value); return; }
  const select = (event.target as HTMLElement).closest<HTMLSelectElement>('select[data-kind-select]');
  if (!select) return;
  root.querySelectorAll<HTMLElement>(`[data-kind-group="${select.dataset.kindSelect}"]`).forEach(panel => {
    panel.hidden = panel.dataset.kind !== select.value;
    // Gizli paneldeki aynı adlı alanlar doğrulamaya ve kayda katılmaz.
    panel.querySelectorAll<HTMLInputElement>('input, select, textarea').forEach(field => { field.disabled = Boolean(panel.hidden); });
  });
});

root.addEventListener('submit', async event => {
  const form = event.target as HTMLFormElement;
  if (form.id !== 'settings-form') return;
  event.preventDefault();
  const fields = new FormData(form);
  // Kayıtlı ayarın kopyası üzerine yazılır: formda olmayan alanlar (ör. flow.bench_pack) korunur.
  const config = JSON.parse(JSON.stringify(dashboard!.config)) as Config;
  const setPath = (path: string, value: unknown) => {
    const keys = path.split('.');
    let node = config as unknown as Record<string, unknown>;
    for (const key of keys.slice(0, -1)) node = (node[key] ??= {}) as Record<string, unknown>;
    node[keys[keys.length - 1]] = value;
  };
  const getPath = (path: string): unknown => path.split('.').reduce<unknown>((node, key) => (node as Record<string, unknown> | undefined)?.[key], config);
  for (const element of Array.from(form.elements) as HTMLInputElement[]) {
    const name = element.name;
    if (!name || element.disabled || name.endsWith('_token') || name === 'agent.fallback.claude' || name === 'agent.fallback.others') continue;
    // Seçili olmayan türün paneli kaydedilmez (aynı alan adı birden çok panelde olabilir).
    if (element.closest('.kind-panel[hidden]') || element.closest('[data-kind-group][hidden]')) continue;
    if (element.type === 'checkbox') setPath(name, element.checked);
    else if (element.type === 'number') { const n = Number(element.value); setPath(name, element.value.trim() !== '' && Number.isFinite(n) ? n : getPath(name)); }
    else if (LIST_FIELDS.has(name)) setPath(name, parseList(element.value));
    else if (ARG_FIELDS.has(name)) setPath(name, element.value.split(/\s+/).filter(Boolean));
    else setPath(name, element.value.trim());
  }
  const others = fields.has('agent.fallback.others') ? parseList(fields.get('agent.fallback.others')).filter((b, i, all) => b !== 'claude' && all.indexOf(b) === i) : config.agent.fallback.filter(b => b !== 'claude');
  config.agent.fallback = fields.has('agent.fallback.claude') ? ['claude', ...others] : others;
  const result = await action(() => invoke<Dashboard>('save_settings', {
    config, trackerToken: String(fields.get('tracker_token') ?? ''), hostToken: String(fields.get('host_token') ?? ''),
  }));
  if (result) {
    dashboard = result;
    const refreshed = await action(() => invoke<Dashboard>('sync_now'));
    if (refreshed) { dashboard = refreshed; selectedIssue = preferredIssue(refreshed.issues); }
    notify(t('toast.saved'));
  }
});

// Pano sık gelir: aynı veri yeniden çizilmez, çizim kare başına bire indirilir, pencere gizliyken ertelenir
// (her olayda tüm DOM'u yeniden kurmak WebView belleğini şişirebilir).
let lastPayload = '';
let renderQueued = false;
function scheduleRender(): void {
  if (renderQueued) return;
  renderQueued = true;
  const run = () => { renderQueued = false; render(); };
  if (document.hidden) document.addEventListener('visibilitychange', run, { once: true }); else requestAnimationFrame(run);
}
// Kaydedilmiş seçim (config.ui.locale) her zaman önce gelir; yoksa bu tarayıcıda seçilen, o da yoksa sistem dili
// (`tr` ile başlıyorsa Türkçe, değilse İngilizce).
function applyLocale(d: Dashboard): void {
  const saved = d.config.ui?.locale;
  const next: Locale = isLocale(saved) ? saved : storedLocale() ?? systemLocale();
  if (next !== locale()) setLocale(next, false);
}
async function changeLocale(next: Locale): Promise<void> {
  setLocale(next);
  try {
    const result = await invoke<Dashboard>('set_ui_locale', { locale: next });
    dashboard = result;
  } catch (error) { notify(String(error)); }
  render();
}
// Sihirbaz kendiliğinden bir kez açılır: ayar ya da belirteç eksikse, belirteçler kasadan okunduktan sonra.
function maybeOpenWizard(d: Dashboard): void {
  if (wizardAutoShown || d.tokens_checked === false) return;
  wizardAutoShown = true;
  const c = d.config;
  if (!c.tracker.url || !c.host.repo || !c.workspace.repo_path || !d.has_tracker_token || !d.has_host_token) openWizard(wizardHost);
}
function receive(d: Dashboard): void { dashboard = d; applyLocale(d); maybeOpenWizard(d); }
const wizardHost: WizardHost = {
  dashboard: () => dashboard!,
  setDashboard: d => { dashboard = d; applyLocale(d); },
  render: () => render(),
  changeLocale,
  esc, icon,
  checkRows,
  finish: async message => {
    const refreshed = await invoke<Dashboard>('sync_now').catch(() => null);
    if (refreshed) { dashboard = refreshed; selectedIssue = preferredIssue(refreshed.issues); }
    view = 'overview';
    notify(message);
  },
};
listen<Dashboard>('dashboard', event => {
  const text = JSON.stringify(event.payload);
  if (text === lastPayload) return;
  lastPayload = text;
  receive(event.payload); if (!selectedIssue) selectedIssue = preferredIssue(event.payload.issues); scheduleRender();
});
invoke<Dashboard>('get_dashboard').then(value => { receive(value); selectedIssue = preferredIssue(value.issues); render(); }).catch(error => showFatal(error, t('app.loadError')));
// B2: platform yetenekleri (uyku engeli vb.). Komut yoksa (eski çekirdek) ayarlar olduğu gibi gösterilir.
invoke<PlatformCapabilities>('platform_capabilities').then(value => { platform = value; if (view === 'settings') render(); }).catch(() => { platform = null; });
render();
loadUsage();
window.setInterval(loadUsage, 120_000);

window.setInterval(tickJobProgress, 15_000);
document.addEventListener('visibilitychange', tickJobProgress);
