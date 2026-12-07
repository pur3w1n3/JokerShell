import { BrandIcon } from "../lib/brandIcon";

export default function SettingsButton({ onClick }: { onClick: () => void }) {
  return (
    <button
      onClick={onClick}
      className="grid size-7 place-items-center rounded-lg text-txt2 transition hover:bg-raised hover:text-txt1"
      title="设置（AI / MCP / 终端）"
    >
      <BrandIcon name="settings" className="size-4" />
    </button>
  );
}
