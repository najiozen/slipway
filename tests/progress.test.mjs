import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import ts from 'typescript';

// Aynı saf TS fonksiyonunu ek bağımlılık veya uygulama başlatmadan çalıştırır.
const { outputText } = ts.transpileModule(readFileSync(new URL('../src/progress.ts', import.meta.url), 'utf8'), {
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext },
});
const { progressAt, queuedProgressAt } = await import(`data:text/javascript;base64,${Buffer.from(outputText).toString('base64')}`);
const started = '2026-11-19T12:00:00Z';
const start = Date.parse(started);
const progress = {
  percent: 1, remaining_secs: 4200, label: '~70 dk kaldı', phase_name: 'Kodlama', tone: 'blue', live: true, slot_active: true,
  done_secs: 180, phase_median_secs: 2700, future_secs: 1500, timeout_secs: 4500, estimated_at: started,
  queue_position: null, estimated_start_at: null,
};

test('15 saniyelik saat backend olayı olmadan süreyi ve yüzdeyi ilerletir', () => {
  const initial = progressAt(progress, started, start);
  const tick = progressAt(progress, started, start + 15_000);
  assert.equal(tick.remaining_secs, initial.remaining_secs - 15);
  assert.ok(tick.percent >= initial.percent);
  assert.equal(progress.remaining_secs, 4200);
});

test('aşama medyanı aşılınca yüzde 10 tabanı ve 99 sınırı korunur', () => {
  const p = progressAt(progress, started, start + 900_000_000);
  assert.equal(p.remaining_secs, 1770);
  assert.equal(p.percent, 99);
  assert.equal(p.label, 'süre aşıldı');
});

test('zaman aşımı tam sınırda değil sınır geçilince gösterilir', () => {
  assert.notEqual(progressAt(progress, started, start + 4_500_000).label, 'süre aşıldı');
  assert.equal(progressAt(progress, started, start + 4_501_000).label, 'süre aşıldı');
});

test('duran, kuyruktaki ve tamamlanmış tahminler saatten etkilenmez', () => {
  for (const p of [
    { ...progress, live: false, percent: 42, label: 'durdu' },
    { ...progress, live: false, percent: 0, label: 'sırada 2 · tahmini başlangıç 15:30' },
    { ...progress, live: false, percent: 100, label: 'tamamlandı' },
  ]) assert.deepEqual(progressAt(p, started, start + 86_400_000), p);
});

test('eski veya gelecek başlangıç zamanı NaN ya da negatif yüzde üretmez', () => {
  for (const at of [null, 'bozuk', '2027-01-01T00:00:00Z']) {
    const p = progressAt(progress, at, start);
    assert.ok(Number.isFinite(p.percent));
    assert.ok(p.percent >= 1);
  }
});

test('kuyruk başlangıcı normal çalışmada sabit, aşama uzadığında ileridedir', () => {
  const queued = { ...progress, live: false, queue_position: 1, estimated_start_at: '2026-11-19T13:00:00Z' };
  const initial = queuedProgressAt(queued, progress, started, start);
  assert.equal(queuedProgressAt(queued, progress, started, start + 15_000).label, initial.label);
  assert.notEqual(queuedProgressAt(queued, progress, started, start + 4_000_000).label, initial.label);
});
