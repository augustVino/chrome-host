import { ENV_COLOR_NAMES, ENV_COLOR_SWATCHES, envGradient, envInitial } from '../lib/envColor';

/** 身份色选择器：8 个色块 + 自动项（环境为「按环境派生」= 按 id 哈希；实例为「继承环境色」）；选中即预览 */
export function EnvColorPicker({
  id,
  name,
  value,
  onChange,
  disabled,
  autoLabel = '自动（按环境派生）',
  autoIndex,
  neutralAutoPreview = false,
}: {
  /** 自动派生预览用的 key（详情页传 env.id；与后端 env_color.rs 一样按 id 哈希，不是按名称） */
  id: string;
  name: string;
  value: string | null;
  onChange: (next: string | null) => void;
  disabled?: boolean;
  /** 自动项文案（实例覆盖色场景传「继承环境色」） */
  autoLabel?: string;
  /** 自动项预览用色板序号（实例继承场景传环境有效色；缺省按 id 哈希） */
  autoIndex?: number;
  /** 自动项用中性占位而非某个具体色号：创建表单里环境 id 尚未生成，按名称冒充 id 预览会在创建后跳色 */
  neutralAutoPreview?: boolean;
}) {
  const selectedIndex = value
    ? ENV_COLOR_SWATCHES.findIndex((c) => c.key === value) + 1
    : 0;
  const gi = selectedIndex > 0 ? selectedIndex : (autoIndex ?? envGradient(id, null));
  const neutral = selectedIndex === 0 && neutralAutoPreview;
  const selectedName = value ? ENV_COLOR_NAMES[value] : undefined;
  return (
    <div className="flex items-start gap-3">
      <span
        className={neutral ? 'tile' : `tile g${gi}`}
        style={
          neutral
            ? { width: 36, height: 36, fontSize: 15, background: 'rgb(var(--ink) / 0.14)', boxShadow: 'none' }
            : { width: 36, height: 36, fontSize: 15 }
        }
      >
        {envInitial(name)}
      </span>
      <div className="min-w-0 flex-1">
        <div className="grid w-max grid-cols-4 gap-2" role="group" aria-label="环境颜色">
          {ENV_COLOR_SWATCHES.map(({ key, color }) => (
            <button
              key={key}
              type="button"
              disabled={disabled}
              aria-label={`环境颜色：${ENV_COLOR_NAMES[key] ?? key}`}
              aria-pressed={value === key}
              title={ENV_COLOR_NAMES[key] ?? key}
              onClick={() => onChange(key)}
              className={`h-8 w-8 rounded-full ring-1 ring-hairline transition disabled:opacity-50 ${
                value === key ? 'ring-2 ring-brand' : 'hover:scale-105'
              }`}
              style={{ background: color }}
            />
          ))}
        </div>
        <div className="mt-2 flex flex-wrap items-center gap-2">
          <button
            type="button"
            disabled={disabled}
            aria-pressed={value === null}
            onClick={() => onChange(null)}
            className={`rounded-full px-2.5 py-1 text-xs font-semibold ring-1 transition disabled:opacity-50 ${
              value === null
                ? 'bg-brand/15 text-brand ring-brand'
                : 'bg-surface-inset text-ink-2 ring-hairline hover:text-ink'
            }`}
          >
            {autoLabel}
          </button>
          {selectedName && <span className="text-xs text-ink-2">已选：{selectedName}</span>}
        </div>
      </div>
    </div>
  );
}
