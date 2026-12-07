import type { UiComponentEvent, UiNode, UiRegion, UiSnapshot } from "../protocol/ui-frame.js";

export type NodeIdentities = Map<string, { type: UiNode["type"] }>;

export interface MountedRegion {
  region: UiRegion;
  nodes: NodeIdentities;
  render?: (snapshot: UiSnapshot) => { root: UiNode; overlay?: UiRegion["overlay"] } | undefined;
  /** True when `render()` constructs a validated `PiComponentAdapter` custom node directly. */
  trustedRoot?: boolean;
  onEvent?: (event: UiComponentEvent) => void;
  onError?: (error: unknown) => void;
  cleanup(): void;
}

export function nodeIdentities(root: UiNode, previous?: NodeIdentities): NodeIdentities {
  const next: NodeIdentities = new Map();
  const visit = (node: UiNode) => {
    const existing = previous?.get(node.id);
    next.set(node.id, existing?.type === node.type ? existing : { type: node.type });
    if (node.type === "column" || node.type === "row") node.children.forEach(visit);
    else if (node.type === "panel" || node.type === "scroll") visit(node.child);
  };
  visit(root);
  return next;
}
