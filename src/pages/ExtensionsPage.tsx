import { useCallback, useEffect, useRef, useState } from 'react';
import { open } from '@tauri-apps/plugin-dialog';
import { revealItemInDir } from '@tauri-apps/plugin-opener';
import { api, errorText } from '../api/client';
import { useStore } from '../store';
import { confirm } from '../components/confirm';
import { PageHeader, btnGhostSm, btnPrimary, btnQuietDanger, inputCls } from '../components/ui';
import { usePageEnter } from '../motion/hooks';
import type { Extension } from '../api/types';

/** 展示层状态 → 语义色（DESIGN.md：状态点 bg-status-*，异常文字加深） */
function StatusBadge({ status }: { status: Extension['status'] }) {
  const map = {
    ready: { dot: 'bg-status-running', text: 'text-ink-2', label: '正常' },
    missing: { dot: 'bg-status-stopped', text: 'text-ink-2', label: '源目录缺失' },
    invalid: { dot: 'bg-status-error', text: 'text-status-error', label: 'manifest 无效' },
  } as const;
  const s = map[status];
  return (
    <span className="flex shrink-0 items-center gap-1.5">
      <span className={`size-2 rounded-full ${s.dot}`} />
      <span className={`text-xs ${s.text}`}>{s.label}</span>
    </span>
  );
}

/** 可配置扩展（声明了 configFile 的物化扩展）的运行时配置编辑器：环境作用域切换 + JSON 文本域。
 * 配置对新启动实例生效；未配置 → 空文本域（保存 '{}' 即清空）。 */
function ConfigEditor({ ext, onClose }: { ext: Extension; onClose: () => void }) {
  const { envs, showToast } = useStore();
  const [scope, setScope] = useState<string>('');
  const [text, setText] = useState('');
  const [saving, setSaving] = useState(false);

  /** 只负责取数，不直接 setText：是否应用结果由 effect 的 alive 守卫决定（快速切作用域时旧请求晚到会覆盖新 scope 的配置） */
  const load = useCallback(
    (envId: string) => api.getExtensionConfig(ext.id, envId || undefined),
    [ext.id],
  );

  useEffect(() => {
    let alive = true;
    load(scope)
      .then((view) => {
        if (!alive) return;
        setText(view.config === null ? '' : JSON.stringify(view.config, null, 2));
      })
      .catch((e) => {
        if (alive) showToast('err', errorText(e));
      });
    return () => {
      alive = false;
    };
  }, [scope, load, showToast]);

  const save = useCallback(async () => {
    let config: unknown = {};
    if (text.trim()) {
      try {
        config = JSON.parse(text);
      } catch {
        showToast('err', '配置不是合法 JSON');
        return;
      }
    }
    setSaving(true);
    try {
      await api.setExtensionConfig(ext.id, config, scope || undefined);
      showToast('ok', `配置已保存（对新启动的实例生效）`);
      onClose();
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setSaving(false);
    }
  }, [text, scope, ext.id, showToast, onClose]);

  return (
    <div className="mx-4 mb-3 rounded-2xl bg-surface-inset p-3">
      {ext.configDocsUrl && ext.configDocsUrl.length > 0 && (
        <p className="mb-2 text-xs text-ink-2">
          配置语法参考：
          {ext.configDocsUrl.map((url, i) => (
            <span key={url}>
              {i > 0 && ' · '}
              <a className="text-accent underline" href={url} target="_blank" rel="noreferrer">
                {url.replace('https://developer.chrome.com', '')}
              </a>
            </span>
          ))}
        </p>
      )}
      <div className="mb-2 flex items-center gap-2">
        <span className="text-xs text-ink-2">作用域</span>
        <select
          className="rounded-xl bg-surface-raised px-2.5 py-1.5 text-xs font-semibold outline-none ring-1 ring-hairline"
          value={scope}
          onChange={(e) => setScope(e.target.value)}
        >
          <option value="">全局默认（未单独配置的环境）</option>
          {envs.map((env) => (
            <option key={env.id} value={env.id}>
              {env.name}
            </option>
          ))}
        </select>
        <span className="ml-auto text-[11px] text-ink-3">仅影响之后启动的实例</span>
      </div>
      <textarea
        className={`${inputCls} h-40 resize-y font-mono text-xs`}
        placeholder='留空保存即写入 {}。按扩展 configFile 声明的 JSON 形状填写'
        value={text}
        onChange={(e) => setText(e.target.value)}
        spellCheck={false}
      />
      <div className="mt-2 flex justify-end gap-1.5">
        <button className={btnGhostSm} onClick={onClose}>
          取消
        </button>
        <button className={btnPrimary} disabled={saving} onClick={save}>
          {saving ? '保存中…' : '保存'}
        </button>
      </div>
    </div>
  );
}

function ExtensionRow({ ext }: { ext: Extension }) {
  const { showToast, fetchExtensions } = useStore();
  const [editing, setEditing] = useState(false);

  const toggle = useCallback(async () => {
    try {
      await api.updateExtension(ext.id, !ext.enabled);
      await fetchExtensions();
    } catch (e) {
      showToast('err', errorText(e));
    }
  }, [ext, fetchExtensions, showToast]);

  const remove = useCallback(async () => {
    const ok = await confirm({
      title: '移除扩展',
      message: [`将从 chrome-host 移除「${ext.name}」的注册。`, '已启动的实例不受影响；源文件不会被删除。'],
      confirmText: '移除',
    });
    if (!ok) return;
    try {
      await api.deleteExtension(ext.id);
      await fetchExtensions();
    } catch (e) {
      showToast('err', errorText(e));
    }
  }, [ext.name, ext.id, fetchExtensions, showToast]);

  const openFolder = useCallback(async () => {
    try {
      await revealItemInDir(ext.sourcePath);
    } catch {
      showToast('err', '无法打开目录（可能已被移动或删除）');
    }
  }, [ext.sourcePath, showToast]);

  return (
    <div className="px-4 py-3">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="flex items-center gap-2">
            <span className="truncate text-sm font-medium text-ink">{ext.name}</span>
            <StatusBadge status={ext.status} />
            {ext.version && <span className="shrink-0 font-mono text-[11px] text-ink-3">v{ext.version}</span>}
          </div>
          {ext.description && <p className="mt-0.5 truncate text-xs text-ink-2">{ext.description}</p>}
          <p className="mt-1 truncate font-mono text-[11px] text-ink-3" title={ext.sourcePath}>
            {ext.sourcePath}
          </p>
        </div>
        <div className="flex shrink-0 items-center gap-1.5 pt-0.5">
          {ext.type === 'system' && ext.configurable && (
            <button className={btnGhostSm} onClick={() => setEditing((v) => !v)}>
              配置
            </button>
          )}
          {ext.type === 'user' && (
            <>
              <button className={btnGhostSm} onClick={toggle}>
                {ext.enabled ? '设为默认禁用' : '设为默认启用'}
              </button>
              <button className={btnGhostSm} onClick={openFolder}>
                Open Folder
              </button>
              <button className={btnQuietDanger} onClick={remove}>
                移除
              </button>
            </>
          )}
        </div>
      </div>
      {editing && <ConfigEditor ext={ext} onClose={() => setEditing(false)} />}
    </div>
  );
}

function GroupCard({ title, items }: { title: string; items: Extension[] }) {
  if (items.length === 0) return null;
  return (
    <section className="gcard row-in mb-4">
      <div className="flex items-center justify-between px-4 pt-4 pb-2">
        <h2 className="text-sm font-medium text-ink">{title}</h2>
        <span className="text-[11px] text-ink-3">{items.length} 项</span>
      </div>
      <div className="divide-y divide-hairline-soft border-t border-hairline-soft pb-1">
        {items.map((ext) => (
          <ExtensionRow key={ext.id} ext={ext} />
        ))}
      </div>
    </section>
  );
}

export default function ExtensionsPage() {
  const { extensions, fetchExtensions, showToast } = useStore();

  useEffect(() => {
    fetchExtensions();
  }, [fetchExtensions]);

  const add = useCallback(async () => {
    const selected = await open({ directory: true, multiple: false, title: '选择扩展目录（含 manifest.json）' });
    if (typeof selected !== 'string') return;
    try {
      await api.registerExtension(selected);
      showToast('ok', '扩展已注册，对新启动的实例生效');
      await fetchExtensions();
    } catch (e) {
      showToast('err', errorText(e));
    }
  }, [fetchExtensions, showToast]);

  const root = useRef<HTMLDivElement>(null);
  usePageEnter(root);

  const system = extensions.filter((e) => e.type === 'system');
  const user = extensions.filter((e) => e.type === 'user');

  return (
    <div ref={root} className="mx-auto max-w-4xl">
      <PageHeader
        title="Extensions"
        sub="默认启用的用户扩展会自动加载进未按实例配置的新启动实例；实例工作台里可显式勾选覆盖（列入即生效）；配置变化只影响之后启动的实例"
        right={
          <button className={`${btnPrimary} btn-lg`} onClick={add}>
            + Add Extension
          </button>
        }
      />

      <GroupCard title="System" items={system} />
      <GroupCard title="User" items={user} />
    </div>
  );
}
