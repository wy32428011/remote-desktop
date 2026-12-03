import React, { useMemo } from "react";

// Compact pure-TypeScript Byte-mode QR generator (EC Level L, Version 1..14)
// so invite links & EndpointIds render as valid scannable QR codes offline.

const GF_EXP = new Uint8Array(512);
const GF_LOG = new Uint8Array(256);
(() => {
  let x = 1;
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x;
    GF_LOG[x] = i;
    x <<= 1;
    if (x & 0x100) x ^= 0x11d;
  }
  for (let i = 255; i < 512; i++) GF_EXP[i] = GF_EXP[i - 255];
})();

function gfMul(a: number, b: number): number {
  if (a === 0 || b === 0) return 0;
  return GF_EXP[GF_LOG[a] + GF_LOG[b]];
}

function rsGeneratorPoly(deg: number): Uint8Array {
  let poly: number[] = [1];
  for (let i = 0; i < deg; i++) {
    const next = new Array(poly.length + 1).fill(0);
    const root = GF_EXP[i];
    for (let j = 0; j < poly.length; j++) {
      next[j] ^= poly[j];
      next[j + 1] ^= gfMul(poly[j], root);
    }
    poly = next;
  }
  return Uint8Array.from(poly);
}

function rsEncode(data: Uint8Array, ecLen: number): Uint8Array {
  const gen = rsGeneratorPoly(ecLen);
  const res = new Uint8Array(data.length + ecLen);
  res.set(data);
  for (let i = 0; i < data.length; i++) {
    const coef = res[i];
    if (coef !== 0) {
      for (let j = 0; j < gen.length; j++) {
        res[i + j] ^= gfMul(gen[j], coef);
      }
    }
  }
  return res.slice(data.length);
}

interface VersionSpec {
  ver: number;
  size: number;
  totalData: number;
  ecPerBlock: number;
  g1Blocks: number;
  g1Data: number;
  g2Blocks: number;
  g2Data: number;
  align: number[];
}

// EC Level L table for Versions 1..14 (supports up to 458 bytes)
const VERSIONS: VersionSpec[] = [
  { ver: 1, size: 21, totalData: 19, ecPerBlock: 7, g1Blocks: 1, g1Data: 19, g2Blocks: 0, g2Data: 0, align: [] },
  { ver: 2, size: 25, totalData: 34, ecPerBlock: 10, g1Blocks: 1, g1Data: 34, g2Blocks: 0, g2Data: 0, align: [6, 18] },
  { ver: 3, size: 29, totalData: 55, ecPerBlock: 15, g1Blocks: 1, g1Data: 55, g2Blocks: 0, g2Data: 0, align: [6, 22] },
  { ver: 4, size: 33, totalData: 80, ecPerBlock: 20, g1Blocks: 1, g1Data: 80, g2Blocks: 0, g2Data: 0, align: [6, 26] },
  { ver: 5, size: 37, totalData: 108, ecPerBlock: 26, g1Blocks: 1, g1Data: 108, g2Blocks: 0, g2Data: 0, align: [6, 30] },
  { ver: 6, size: 41, totalData: 136, ecPerBlock: 18, g1Blocks: 2, g1Data: 68, g2Blocks: 0, g2Data: 0, align: [6, 34] },
  { ver: 7, size: 45, totalData: 156, ecPerBlock: 20, g1Blocks: 2, g1Data: 78, g2Blocks: 0, g2Data: 0, align: [6, 22, 38] },
  { ver: 8, size: 49, totalData: 194, ecPerBlock: 24, g1Blocks: 2, g1Data: 97, g2Blocks: 0, g2Data: 0, align: [6, 24, 42] },
  { ver: 9, size: 53, totalData: 232, ecPerBlock: 30, g1Blocks: 2, g1Data: 116, g2Blocks: 0, g2Data: 0, align: [6, 26, 46] },
  { ver: 10, size: 57, totalData: 274, ecPerBlock: 18, g1Blocks: 2, g1Data: 68, g2Blocks: 2, g2Data: 69, align: [6, 28, 50] },
  { ver: 11, size: 61, totalData: 324, ecPerBlock: 20, g1Blocks: 4, g1Data: 81, g2Blocks: 0, g2Data: 0, align: [6, 30, 54] },
  { ver: 12, size: 65, totalData: 370, ecPerBlock: 24, g1Blocks: 2, g1Data: 92, g2Blocks: 2, g2Data: 93, align: [6, 32, 58] },
  { ver: 13, size: 69, totalData: 428, ecPerBlock: 26, g1Blocks: 4, g1Data: 107, g2Blocks: 0, g2Data: 0, align: [6, 34, 62] },
  { ver: 14, size: 73, totalData: 461, ecPerBlock: 30, g1Blocks: 3, g1Data: 115, g2Blocks: 1, g2Data: 116, align: [6, 26, 46, 66] },
];

function buildQrMatrix(text: string): boolean[][] | null {
  const bytes = new TextEncoder().encode(text);
  const spec = VERSIONS.find((v) => {
    const hdrBits = v.ver >= 10 ? 20 : 12;
    return Math.ceil((hdrBits + bytes.length * 8 + 4) / 8) <= v.totalData;
  });
  if (!spec) return null;

  const bits: number[] = [];
  const pushBits = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) bits.push((val >> i) & 1);
  };
  pushBits(0b0100, 4); // Byte mode
  pushBits(bytes.length, spec.ver >= 10 ? 16 : 8);
  for (const b of bytes) pushBits(b, 8);
  const maxBits = spec.totalData * 8;
  pushBits(0, Math.min(4, maxBits - bits.length));
  while (bits.length % 8 !== 0) bits.push(0);
  let padIdx = 0;
  while (bits.length < maxBits) {
    pushBits(padIdx % 2 === 0 ? 0xec : 0x11, 8);
    padIdx++;
  }

  const dataBytes = new Uint8Array(spec.totalData);
  for (let i = 0; i < spec.totalData; i++) {
    let val = 0;
    for (let b = 0; b < 8; b++) val = (val << 1) | bits[i * 8 + b];
    dataBytes[i] = val;
  }

  const dataBlocks: Uint8Array[] = [];
  const ecBlocks: Uint8Array[] = [];
  let offset = 0;
  for (let b = 0; b < spec.g1Blocks; b++) {
    const slice = dataBytes.slice(offset, offset + spec.g1Data);
    dataBlocks.push(slice);
    ecBlocks.push(rsEncode(slice, spec.ecPerBlock));
    offset += spec.g1Data;
  }
  for (let b = 0; b < spec.g2Blocks; b++) {
    const slice = dataBytes.slice(offset, offset + spec.g2Data);
    dataBlocks.push(slice);
    ecBlocks.push(rsEncode(slice, spec.ecPerBlock));
    offset += spec.g2Data;
  }

  const stream: number[] = [];
  const maxDataLen = Math.max(...dataBlocks.map((b) => b.length));
  for (let i = 0; i < maxDataLen; i++) {
    for (const blk of dataBlocks) if (i < blk.length) stream.push(blk[i]);
  }
  for (let i = 0; i < spec.ecPerBlock; i++) {
    for (const ec of ecBlocks) stream.push(ec[i]);
  }

  const n = spec.size;
  const grid: number[][] = Array.from({ length: n }, () => new Array(n).fill(-1));
  const reserved: boolean[][] = Array.from({ length: n }, () => new Array(n).fill(false));

  const setFixed = (r: number, c: number, dark: boolean) => {
    if (r >= 0 && r < n && c >= 0 && c < n) {
      grid[r][c] = dark ? 1 : 0;
      reserved[r][c] = true;
    }
  };

  const drawFinder = (r0: number, c0: number) => {
    for (let dr = -1; dr <= 7; dr++) {
      for (let dc = -1; dc <= 7; dc++) {
        const r = r0 + dr;
        const c = c0 + dc;
        if (r < 0 || r >= n || c < 0 || c >= n) continue;
        const inOuter = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6;
        const dark =
          inOuter &&
          (dr === 0 ||
            dr === 6 ||
            dc === 0 ||
            dc === 6 ||
            (dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4));
        setFixed(r, c, dark);
      }
    }
  };
  drawFinder(0, 0);
  drawFinder(0, n - 7);
  drawFinder(n - 7, 0);

  for (let i = 8; i < n - 8; i++) {
    setFixed(6, i, i % 2 === 0);
    setFixed(i, 6, i % 2 === 0);
  }

  if (spec.align.length > 0) {
    for (const ar of spec.align) {
      for (const ac of spec.align) {
        if (reserved[ar][ac]) continue;
        for (let dr = -2; dr <= 2; dr++) {
          for (let dc = -2; dc <= 2; dc++) {
            const dark = Math.abs(dr) === 2 || Math.abs(dc) === 2 || (dr === 0 && dc === 0);
            setFixed(ar + dr, ac + dc, dark);
          }
        }
      }
    }
  }

  setFixed(n - 8, 8, true);

  // Reserve format info & version info areas
  for (let i = 0; i < 9; i++) {
    if (i !== 6) {
      reserved[8][i] = true;
      reserved[i][8] = true;
    }
  }
  for (let i = 0; i < 8; i++) {
    reserved[8][n - 1 - i] = true;
    if (i < 7) reserved[n - 1 - i][8] = true;
  }
  if (spec.ver >= 7) {
    let vbits = spec.ver;
    for (let i = 0; i < 12; i++) vbits = (vbits << 1) ^ ((vbits >> 11) * 0x1f25);
    const vcode = (spec.ver << 12) | vbits;
    for (let i = 0; i < 18; i++) {
      const dark = ((vcode >> i) & 1) === 1;
      const r = Math.floor(i / 3);
      const c = n - 11 + (i % 3);
      setFixed(r, c, dark);
      setFixed(c, r, dark);
    }
  }

  const streamBits: number[] = [];
  for (const byte of stream) {
    for (let b = 7; b >= 0; b--) streamBits.push((byte >> b) & 1);
  }
  let bitIdx = 0;
  let up = true;
  for (let col = n - 1; col >= 1; col -= 2) {
    if (col === 6) col--;
    for (let step = 0; step < n; step++) {
      const r = up ? n - 1 - step : step;
      for (const c of [col, col - 1]) {
        if (!reserved[r][c]) {
          const bit = bitIdx < streamBits.length ? streamBits[bitIdx++] : 0;
          // Mask 0: (r + c) % 2 === 0
          const masked = ((r + c) % 2 === 0 ? 1 : 0) ^ bit;
          grid[r][c] = masked;
        }
      }
    }
    up = !up;
  }

  // Format bits for EC L (01) + Mask 0 (000) -> 0b01000 masked with 0x5412 -> 0x77c4
  const fmt = 0x77c4;
  for (let i = 0; i < 15; i++) {
    const dark = ((fmt >> i) & 1) === 1;
    if (i < 6) grid[8][i] = dark ? 1 : 0;
    else if (i < 8) grid[8][i + 1] = dark ? 1 : 0;
    else grid[8][n - 15 + i] = dark ? 1 : 0;

    if (i < 7) grid[n - 1 - i][8] = dark ? 1 : 0;
    else if (i === 7) grid[8][8] = dark ? 1 : 0;
    else if (i === 8) grid[7][8] = dark ? 1 : 0;
    else grid[14 - i][8] = dark ? 1 : 0;
  }

  return grid.map((row) => row.map((v) => v === 1));
}

export const QrCodeSvg: React.FC<{ value: string; size?: number }> = ({
  value,
  size = 148,
}) => {
  const matrix = useMemo(() => buildQrMatrix(value), [value]);

  if (!matrix) {
    return (
      <div
        style={{ width: size, height: size }}
        className="rounded-lg bg-slate-900 border border-slate-700 flex items-center justify-center text-[11px] text-slate-400 p-3 text-center"
      >
        内容过长，请使用复制链接
      </div>
    );
  }

  const n = matrix.length;
  return (
    <div className="p-2 bg-white rounded-xl inline-block shadow-sm">
      <svg
        width={size}
        height={size}
        viewBox={`0 0 ${n + 2} ${n + 2}`}
        shapeRendering="crispEdges"
      >
        <rect x={0} y={0} width={n + 2} height={n + 2} fill="#ffffff" />
        {matrix.map((row, r) =>
          row.map((dark, c) =>
            dark ? <rect key={`${r}-${c}`} x={c + 1} y={r + 1} width={1} height={1} fill="#090D16" /> : null
          )
        )}
      </svg>
    </div>
  );
};
