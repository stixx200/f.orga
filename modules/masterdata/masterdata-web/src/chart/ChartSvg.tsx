import { forwardRef, memo, useId, useMemo } from 'react';
import { assignmentKey, type ChartNode, type ChartScene, chartPersonName, chartText, type HolderIndex } from '@forga/masterdata-contracts';

const FONT = 'Helvetica, Arial, sans-serif';
const lineOf = (fontSize: number) => fontSize + 1.5;

/** Text that fits the width of a box (rough estimate of the glyph width); cuts by code points, never inside a pair. */
function fit(text: string, width: number, fontSize: number): string {
  const capacity = Math.max(3, Math.floor((width - 8) / (fontSize * 0.5)));
  const glyphs = Array.from(text);
  return glyphs.length <= capacity ? text : `${glyphs.slice(0, capacity - 1).join('')}…`;
}

/** Fits `count` lines into a box: more columns and a smaller font before anything overflows; the rest becomes "+N". */
export function fitLines(count: number, width: number, height: number, fontSize: number): { columns: number; fontSize: number; shown: number } {
  for (let size = fontSize; size >= 6; size -= 1) {
    for (let columns = 1; columns <= 4; columns++) {
      const rows = Math.ceil(count / columns);
      // A column needs room for about ten characters.
      if (width / columns >= size * 5 && rows * lineOf(size) <= height - 1) return { columns, fontSize: size, shown: count };
    }
  }
  const capacity = Math.max(1, Math.floor((height - 1) / lineOf(6))) * 3;
  return { columns: 3, fontSize: 6, shown: Math.max(1, Math.min(count, capacity - 1)) };
}

interface Labels {
  /** Accessible name of the whole drawing. */
  chart: string;
  /** Shown for holders the viewer may not see. */
  hidden: string;
  /** Vacant function. */
  vacant: string;
}

interface Props {
  scene: ChartScene;
  language: string;
  holders: HolderIndex;
  namesVisible: boolean;
  labels: Labels;
  /** Width in px of the whole drawing (the viewBox keeps the proportions). */
  width: number;
  /** Fills the width of the container and scales the height with it (print). */
  fluid?: boolean;
}

interface Resolved {
  lines: string[];
  tooltip: string;
  /** The names are hidden from the viewer (not vacant). */
  hidden: boolean;
}

function resolve(node: ChartNode, titles: Map<string, ChartNode>, language: string, holders: HolderIndex, namesVisible: boolean, labels: Labels): Resolved {
  const own = chartText(node.text, language);
  let lines: string[] = own ? own.split('\n') : [];
  let tooltip = own;
  let hidden = false;
  if (node.kind === 'holder') {
    const title = node.holderOf ? titles.get(node.holderOf) : undefined;
    const binding = title?.binding;
    if (binding) {
      const persons = holders.get(assignmentKey(binding)) ?? [];
      hidden = !namesVisible;
      lines = hidden ? [labels.hidden] : persons.length > 0 ? persons.map(chartPersonName) : [labels.vacant];
      tooltip = `${chartText(title?.text, language)}: ${hidden ? labels.hidden : lines.join(', ')}`;
    }
  }
  const description = node.description ? chartText(node.description, language) : '';
  if (description) tooltip = `${tooltip}\n${description}`;
  return { lines, tooltip, hidden };
}

/** The chart as SVG: scales and prints; every box has a title (tooltip) and the drawing a name. */
export const ChartSvg = memo(forwardRef<SVGSVGElement, Props>(function ChartSvg({ scene, language, holders, namesVisible, labels, width, fluid = false }, ref) {
  const id = useId();
  const titles = useMemo(() => new Map(scene.nodes.map((n) => [n.id, n])), [scene.nodes]);
  return (
    <svg
      ref={ref}
      xmlns="http://www.w3.org/2000/svg"
      viewBox={`0 0 ${scene.width} ${scene.height}`}
      width={fluid ? undefined : width}
      height={fluid ? undefined : (width * scene.height) / Math.max(1, scene.width)}
      role="img"
      aria-labelledby={id}
      style={{ background: '#ffffff', display: 'block', ...(fluid ? { width: '100%', height: 'auto' } : {}) }}
    >
      <title id={id}>{labels.chart}</title>
      {scene.nodes.map((node) => {
        const { lines, tooltip, hidden } = resolve(node, titles, language, holders, namesVisible, labels);
        const isHolder = node.kind === 'holder';
        const layout = isHolder && lines.length > 1 ? fitLines(lines.length, node.w, node.h, node.fontSize) : { columns: 1, fontSize: node.fontSize, shown: lines.length };
        const shownLines = layout.shown < lines.length ? [...lines.slice(0, layout.shown), `+${lines.length - layout.shown}`] : lines;
        const rows = Math.ceil(shownLines.length / layout.columns);
        const lh = lineOf(layout.fontSize);
        return (
          <g key={node.id}>
            {tooltip && <title>{tooltip}</title>}
            <rect x={node.x} y={node.y} width={node.w} height={node.h} fill={node.fill} stroke={node.stroke} strokeWidth={node.kind === 'band' ? 0.5 : 1} />
            {node.kind === 'band' ? (
              lines.length > 0 && <text x={node.x + 6} y={node.y + 10} fontFamily={FONT} fontSize={9} fill={node.color} opacity={0.8}>{fit(lines[0] ?? '', node.w, 9)}</text>
            ) : (
              shownLines.map((line, index) => {
                const column = index % layout.columns;
                const row = Math.floor(index / layout.columns);
                const cellW = node.w / layout.columns;
                const x = node.x + cellW * column + cellW / 2;
                const y = node.y + (node.h - rows * lh) / 2 + (row + 0.78) * lh;
                return (
                  <text key={index} x={x} y={y} textAnchor="middle" fontFamily={FONT} fontSize={layout.fontSize} fontWeight={node.bold ? 700 : 400} fill={hidden ? '#888888' : node.color} fontStyle={hidden ? 'italic' : undefined}>
                    {fit(line, cellW, layout.fontSize)}
                  </text>
                );
              })
            )}
          </g>
        );
      })}
      {scene.edges.map((edge) => (
        <polyline
          key={edge.id}
          points={edge.points.map(([x, y]) => `${x},${y}`).join(' ')}
          fill="none"
          stroke={edge.color === 'none' ? '#555555' : edge.color}
          strokeWidth={edge.width}
          strokeDasharray={edge.dashed ? '8 5' : undefined}
          strokeLinejoin="round"
          aria-hidden="true"
        />
      ))}
    </svg>
  );
}));

const visuallyHidden = { position: 'absolute', width: 1, height: 1, margin: -1, padding: 0, overflow: 'hidden', clip: 'rect(0 0 0 0)', whiteSpace: 'nowrap', border: 0 } as const;

/** Text alternative of the drawing for screen readers: every box with its holders and description. */
export const ChartTextAlternative = memo(function ChartTextAlternative({ scene, language, holders, namesVisible, labels }: Omit<Props, 'width' | 'fluid'>) {
  const titles = new Map(scene.nodes.map((n) => [n.id, n]));
  const holderOfTitle = new Map(scene.nodes.filter((h) => h.holderOf).map((h) => [h.holderOf as string, h]));
  const items = scene.nodes
    .filter((n) => n.kind === 'title' && chartText(n.text, language))
    .map((n) => {
      const holder = holderOfTitle.get(n.id);
      const holderText = holder ? resolve(holder, titles, language, holders, namesVisible, labels).lines.filter(Boolean).join(', ') : '';
      const description = n.description ? chartText(n.description, language) : '';
      return { id: n.id, text: [chartText(n.text, language), holderText, description].filter(Boolean).join(': ') };
    });
  return (
    <ul style={visuallyHidden} aria-label={labels.chart}>
      {items.map((item) => <li key={item.id}>{item.text}</li>)}
    </ul>
  );
});
