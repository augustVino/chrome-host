import { ENV_COLOR_SWATCHES, envGradient, envInitial } from '../lib/envColor';

/** 身份色选择器：8 个色块 + 自动项（环境为「按名称派生」；实例为「继承环境色」）；选中即预览 */
export function EnvColorPicker({
  id,
  name,
  value,
  onChange,
  disabled,
  autoLabel = '自动（按名称派生）',
  autoIndex,
}: {
  /** 自动派生预览用的 key（创建表单用名称占位，详情页用 env.id） */
  id: string;
  name: string;
  value: string | null;
  onChange: (next: string | null) => void;
  disabled?: boolean;
  /** 自动项文案（实例覆盖色场景传「继承环境色」） */
  autoLabel?: string;
  /** 自动项预览用色板序号（实例继承场景传环境有效色；缺省按 id 哈希） */
  autoIndex?: number;
}) {
  const selectedIndex = value
    ? ENV_COLOR_SWATCHES.findIndex((c) => c.key === value) + 1
    : 0;
  const gi = selectedIndex > 0 ? selectedIndex : (autoIndex ?? envGradient(id, null));
  return (
    <div className="flex flex-wrap items-center gap-3">
      <span className={`tile g${gi}`} style={{ width: 36, height: 36, fontSize: 15 }}>
        {envInitial(name)}
      </span>
      <div className="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          disabled={disabled}
          aria-pressed={value === null}
          onClick={() => onChange(null)}
          className={`rounded-full px-2.5 py-1 text-[11px] font-semibold ring-1 transition disabled:opacity-50 ${
            value === null
              ? 'bg-brand/15 text-brand ring-brand'
              : 'bg-surface-inset text-ink-2 ring-hairline hover:text-ink'
          }`}
        >
          {autoLabel}
        </button>
        {ENV_COLOR_SWATCHES.map(({ key, color }) => (
          <button
            key={key}
            type="button"
            disabled={disabled}
            aria-label={`环境颜色 ${key}`}
            aria-pressed={value === key}
            title={key}
            onClick={() => onChange(key)}
            className={`h-7 w-7 rounded-full ring-1 ring-hairline transition disabled:opacity-50 ${
              value === key ? 'ring-2 ring-brand' : 'hover:scale-105'
            }`}
            style={{ background: color }}
          />
        ))}
      </div>
    </div>
  );
}
