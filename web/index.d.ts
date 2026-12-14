/** Host contract for the dependency-free <jiji-review> custom element.
 * File and row indices are zero-based. Hunk and source line numbers start at 1.
 */
export type Input =
  | { url: string }
  | { patch: string; title?: string; demo?: boolean }
  | { bundle: string | object };
export type Side = "old" | "new";
export interface Target {
  hunk: number;
  lineIndex?: number;
  line?: number | null;
  side?: Side | null;
}
export interface Manifest {
  source: "github" | "jiji" | "patch" | "sample";
  title: string;
  id: string;
  project?: string;
  link?: string;
  pull?: number;
  head?: string;
  author?: string;
  commit?: string;
  commits?: { id: string; title: string; author?: string }[];
  warnings?: string[];
  files: {
    path: string;
    from?: string | null;
    status: string;
    kind: string;
    /** Old and new byte counts, when available. */
    sizes?: [number | null, number | null];
    mode?: string;
    partial: boolean;
    fileOnly: boolean;
    owners: string[];
    additions: number;
    deletions: number;
    hunks: number;
  }[];
}
export interface State {
  serial: number;
  durable: boolean;
  notes: {
    id: number | string;
    author?: string;
    path: string;
    body: string;
    hunk?: number | null;
    line?: number | null;
    side?: Side | null;
    state: "current" | "moved" | "stale";
    inherited?: boolean;
    resolved: boolean;
  }[];
  marks: { reviewed: boolean; count: number; bits: (boolean | null)[] }[];
}
export type Edit =
  | { kind: "mark"; file: number; hunk?: number; reviewed: boolean }
  | { kind: "note"; file: number; body: string; hunk?: number; line?: number; side?: Side }
  | { kind: "resolve"; id: string | number };
export interface Cell {
  index: number;
  old: number | null;
  next: number | null;
  peer?: string;
  line: {
    kind: "removed" | "added" | "context";
    pair?: number | null;
    eof?: boolean;
  } & ({ text: string } | { segments: { text: string; changed: boolean }[] });
}
export interface PageRequest {
  file: number;
  split: boolean;
  /** Ordered file indices initialize a continuous view. True continues scrolling it. */
  list?: boolean | number[];
  folded?: number[];
  /** First row, default 0. A jump chooses a window containing the target. */
  start?: number;
  /** From 1 to 450 rows, default 160. */
  size?: number;
  target?: Target | null;
}
export interface Page {
  total: number;
  first: number;
  at: number | null;
  columns: number;
  starts?: number[];
  rows: (
    | { heading: true; file: number; closed: boolean }
    | { file?: number; hunk: number; old?: number; next?: number; context?: string | null }
    | { file?: number; n: number; a?: Cell | null; b?: Cell | null }
  )[];
}
export type Feedback = {
  actions: (
    | { action: "mark"; path: string; reviewed: boolean; hunk: number | null }
    | { action: "note"; path: string; body: string; anchor: { hunk: number; line: [Side, number] | null } | null }
  )[];
} & (
  | { format: "jiji.feedback/1"; commit_id: string; change_id: string; version: number }
  | { format: "jiji.notes/1"; source: string; revision: string }
);
export type ViewedPlan = Record<"pull" | "push", { file: number; path: string; reviewed: boolean }[]>;
export interface BackendCalls {
  open: [Input, { doc: Manifest; state: State }];
  page: [PageRequest, Page];
  image: [{ file: number }, { old?: Blob; new?: Blob }];
  /** Highlight offsets are UTF-16 indices into the original line, end exclusive. */
  find: [
    { query: string },
    { matches: (Target & { file: number; start?: number; end?: number })[]; limited: boolean },
  ];
  edit: [Edit, State];
  feedback: [undefined, Feedback];
  related: [undefined, { name: string; url: string }[]];
  preview: [{ token: string }, ViewedPlan];
  sync: [{ token: string; direction: "pull" | "push"; plan: ViewedPlan }, State];
}
export interface ReviewBackend {
  call<K extends keyof BackendCalls>(
    type: K,
    ...args: BackendCalls[K][0] extends undefined ? [] : [BackendCalls[K][0]]
  ): Promise<BackendCalls[K][1]>;
  close(): void;
}
export interface JijiReview extends HTMLElement {
  open(input: Input): Promise<void>;
  backendFactory?: () => ReviewBackend;
}
declare global {
  interface HTMLElementTagNameMap {
    "jiji-review": JijiReview;
  }
}
