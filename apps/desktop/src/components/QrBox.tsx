import { useEffect, useState } from "react";
import QRCode from "qrcode";

interface QrBoxProps {
  value: string;
  size?: number;
}

export function QrBox({ value, size = 128 }: QrBoxProps) {
  const [svg, setSvg] = useState<string>("");

  useEffect(() => {
    let active = true;
    QRCode.toString(value, {
      type: "svg",
      margin: 1,
      width: size,
      color: { dark: "#161618", light: "#FFFFFF" },
    })
      .then((res) => {
        if (active) setSvg(res);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [value, size]);

  return (
    <div
      className="rounded-[12px] border border-[var(--border)] bg-white p-2"
      style={{ width: size + 16, height: size + 16 }}
      dangerouslySetInnerHTML={{ __html: svg }}
    />
  );
}
