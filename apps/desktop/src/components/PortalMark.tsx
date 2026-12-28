interface PortalMarkProps {
  size?: number;
}

/**
 * Unified PortalLAN geometric brand mark:
 * Two interlocking device frames bridged by a shared encrypted portal lens.
 */
export function PortalMark({ size = 32 }: PortalMarkProps) {
  return (
    <div
      className="flex shrink-0 items-center justify-center rounded-[9px]"
      style={{
        width: size,
        height: size,
        background: "#141416",
        border: "1px solid var(--border-strong)",
      }}
    >
      <svg
        width={Math.round(size * 0.72)}
        height={Math.round(size * 0.72)}
        viewBox="0 0 108 108"
        fill="none"
        xmlns="http://www.w3.org/2000/svg"
      >
        <rect
          x="22"
          y="22"
          width="40"
          height="40"
          rx="10"
          stroke="#8D8A82"
          strokeWidth="6.5"
        />
        <rect
          x="46"
          y="46"
          width="40"
          height="40"
          rx="10"
          stroke="#F2F1EC"
          strokeWidth="6.5"
        />
        <path
          d="M52 46 H62 V56 A6 6 0 0 1 56 62 H46 V52 A6 6 0 0 1 52 46 Z"
          fill="#F2F1EC"
        />
      </svg>
    </div>
  );
}
