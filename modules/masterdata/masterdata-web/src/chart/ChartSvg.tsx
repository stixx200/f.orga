import { forwardRef } from 'react';
import { assignmentKey, type ChartNode, type ChartScene, chartPersonName, chartText, type HolderIndex } from '@forga/masterdata-contracts';

const FONT = 'Helvetica, Arial, sans-serif';

/** Text that fits the width of a box (rough estimate of the glyph width); the full text stays in the tooltip. */
function fit(text: string, width: number, fontSize: number): string {
  const capacity = Math.max(3, Math.floor((width - 8) / (fontSize * 0.5)));
  return text.length <= capacity ? text : `${text.slice(0, capacity - 1)}…`;
}

const lineOf = (n: ChartNode) => n.fontSize + 1.5;

interface Props {
  scene: ChartScene;
  language: string;
  holders: HolderIndex;
  namesVisible: boolean;
  /** Shown instead of holders that nobody holds. */
  emptyHolder?: string;
  /** Width in px of the whole drawing (the viewBox keeps the proportions). */
  width: number;
  onSelect?: (node: ChartNode) => void;
}

/** The chart as SVG: scales and prints; every box has a title and aria-label as text alternative. */
export const ChartSvg = forwardRef<SVGSVGElement, Props>(function ChartSvg({ scene, language, holders, namesVisible, emptyHolder = '–', width, onSelect }, ref) {
  const titles = new Map(scene.nodes.map((n) => [n.id, n]));
  return (
    <svg
      ref={ref}
      xmlns="http://www.w3.org/2000/svg"
      viewBox={`0 0 ${scene.width} ${scene.height}`}
      width={width}
      height={(width * scene.height) / scene.width}
      role="img"
      style={{ background: '#ffffff', display: 'block' }}
    >
      {scene.nodes.map((node) => {
        const own = chartText(node.text, language);
        let lines: string[] = own ? own.split('\n') : [];
        let tooltip = own;
        let holderTitle: ChartNode | undefined;
        if (node.kind === 'holder') {
          holderTitle = node.holderOf ? titles.get(node.holderOf) : undefined;
          const binding = holderTitle?.binding;
          if (binding) {
            const persons = holders.get(assignmentKey(binding)) ?? [];
            lines = persons.length > 0 ? persons.map(chartPersonName) : namesVisible ? [emptyHolder] : [];
            tooltip = `${chartText(holderTitle?.text, language)}: ${lines.join(', ')}`;
          }
        }
        const description = node.description ? chartText(node.description, language) : '';
        if (description) tooltip = `${tooltip}\n${description}`;
        const maxLines = Math.max(1, Math.floor(node.h / lineOf(node)));
        // More names than lines: lay them out in two columns.
        const columns = node.kind === 'holder' && lines.length > maxLines ? 2 : 1;
        const rows = Math.ceil(lines.length / columns);
        const anchorX = node.kind === 'band' ? node.x + 6 : node.x + node.w / 2;
        const clickable = onSelect && node.kind === 'title';
        return (
          <g key={node.id} aria-label={tooltip || undefined} onClick={clickable ? () => onSelect(node) : undefined} style={clickable ? { cursor: 'pointer' } : undefined}>
            {tooltip && <title>{tooltip}</title>}
            <rect x={node.x} y={node.y} width={node.w} height={node.h} fill={node.fill} stroke={node.stroke === 'none' ? 'none' : node.stroke} strokeWidth={node.kind === 'band' ? 0.5 : 1} />
            {node.kind === 'band' ? (
              lines.length > 0 && (
                <text x={node.x + 6} y={node.y + 10} fontFamily={FONT} fontSize={9} fill={node.color} opacity={0.8}>{fit(lines[0] ?? '', node.w, 9)}</text>
              )
            ) : (
              lines.map((line, index) => {
                const column = index % columns;
                const row = Math.floor(index / columns);
                const cellW = node.w / columns;
                const x = columns === 1 ? anchorX : node.x + cellW * column + cellW / 2;
                const y = node.y + (node.h - rows * lineOf(node)) / 2 + (row + 0.78) * lineOf(node);
                return (
                  <text key={index} x={x} y={y} textAnchor="middle" fontFamily={FONT} fontSize={node.fontSize} fontWeight={node.bold ? 700 : 400} fill={node.color}>
                    {fit(line, cellW, node.fontSize)}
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
          stroke={edge.color}
          strokeWidth={edge.width}
          strokeDasharray={edge.dashed ? '8 5' : undefined}
          strokeLinejoin="round"
          aria-hidden="true"
        />
      ))}
    </svg>
  );
});
