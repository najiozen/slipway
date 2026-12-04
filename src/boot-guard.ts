// Açılış ya da çizim hatası beyaz ekran bırakmasın: hata metni pencereye yazılır.
// main.ts'te ilk içe aktarılan modüldür; diğer modüllerin yüklenmesinde fırlayan hata da yakalanır.
import { invoke } from '@tauri-apps/api/core';
import { t } from './i18n';
export function showFatal(error: unknown, where: string): void {
  const text = error instanceof Error ? `${error.message}\n${error.stack ?? ''}` : String(error ?? t('fatal.unknown'));
  console.error(where, error);
  let box = document.getElementById('fatal-error');
  if (!box) {
    box = document.createElement('div');
    box.id = 'fatal-error';
    box.setAttribute('style', 'position:fixed;left:16px;right:16px;bottom:16px;max-height:45vh;overflow:auto;z-index:99999;padding:14px 16px;border-radius:10px;background:#2a1215;color:#ffd7d7;border:1px solid #a33;font:12px/1.5 ui-monospace,Menlo,monospace;white-space:pre-wrap');
    const head = document.createElement('div');
    head.setAttribute('style', 'display:flex;gap:12px;align-items:center;margin-bottom:8px;font:600 13px system-ui');
    head.textContent = t('fatal.title');
    const reload = document.createElement('button');
    reload.textContent = t('fatal.reload');
    reload.addEventListener('click', () => location.reload());
    head.appendChild(reload);
    // Kutu altındaki düğmeleri örtebilir; normal akış sürüyorsa kullanıcı kapatabilsin (yeni hata gelirse yeniden açılır).
    const close = document.createElement('button');
    close.textContent = t('fatal.close');
    close.addEventListener('click', () => box?.remove());
    head.appendChild(close);
    box.appendChild(head);
    (document.body ?? document.documentElement).appendChild(box);
  }
  // Her çizimde düşen aynı hata satır satır birikmesin: aynı ileti bir kez yazılır, en çok son 20 farklı ileti kalır.
  const line = `${where}: ${text}`;
  if (Array.from(box.querySelectorAll('[data-fatal-entry]')).some(node => node.textContent === line)) return;
  const entry = document.createElement('div');
  entry.setAttribute('data-fatal-entry', '');
  entry.textContent = line;
  box.appendChild(entry);
  const entries = box.querySelectorAll('[data-fatal-entry]');
  for (let i = 0; i < entries.length - 20; i++) entries[i].remove();
}

window.addEventListener('error', event => showFatal(event.error ?? event.message, t('fatal.script')));
window.addEventListener('unhandledrejection', event => showFatal(event.reason, t('fatal.unhandled')));

// Sayfa yüklendi ve betik çalışıyor: Rust'taki açılış nöbeti pencereyi yeniden yüklemez. Burada, diğer modüllerden önce
// denir; sonraki bir modül yüklenirken hata fırlatırsa yeniden yükleme düzeltmez, hata ekranda kalır.
invoke('ui_ready').catch(error => showFatal(error, 'ui_ready'));
