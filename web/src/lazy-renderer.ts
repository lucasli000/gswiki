/** Lazy WebGL bootstrap.
 *
 * The splat renderer pulls in three.js (~600KB) and used to be constructed at
 * module top level. On a machine without WebGL that threw before any other
 * feature was bound, so search, reading and settings were all dead. The renderer
 * is now a dynamic import behind a capability check, and returning null means
 * "render the list view instead".
 */
import type { GaussianSplatRenderer } from './splat-renderer';

export type RendererHandle = GaussianSplatRenderer;

export function webglAvailable(): boolean {
  // Test/debug hook: `?no-webgl=1` exercises the list-view fallback on a machine
  // that has WebGL. Without it the fallback can only be tested on a broken host.
  try {
    if (new URLSearchParams(window.location.search).get("no-webgl") === "1") return false;
  } catch {
    // fall through to the real capability check
  }
  try {
    const canvas = document.createElement('canvas');
    return Boolean(canvas.getContext('webgl2') || canvas.getContext('webgl'));
  } catch {
    return false;
  }
}

export async function loadRenderer(canvas: HTMLCanvasElement): Promise<RendererHandle | null> {
  if (!webglAvailable()) return null;
  try {
    const module = await import('./splat-renderer');
    return new module.GaussianSplatRenderer(canvas);
  } catch (error) {
    console.warn('splat renderer unavailable; falling back to the list view', error);
    return null;
  }
}
