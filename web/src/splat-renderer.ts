import * as THREE from 'three';
import { OrbitControls } from 'three/addons/controls/OrbitControls.js';

export interface SplatData {
  splat_id: string;
  owner: string;
  knowledge_id: string;
  revision_id: string;
  role: string;
  title: string;
  kind: string;
  score: number;
  center: [number, number, number];
  radii: [number, number, number];
  rgba: [number, number, number, number];
}

export interface RelationEdge {
  relation_id: string;
  revision_id?: string;
  predicate: string;
  /** Explicit endpoints. Edges used to be anchored on `relation_id`, which is
   *  the relation's own Canonical id and almost never present in the slice, so
   *  every line was skipped. */
  from_id?: string;
  to_id?: string;
  family?: string;
  strength?: string;
  cross_domain?: boolean;
  chainable?: boolean;
  participants: Array<{ role: string; knowledge_id: string }>;
}

export interface SceneData {
  operation_id: string;
  snapshot_id: string;
  splat_count: number;
  edge_count: number;
  projection: string;
  splats: SplatData[];
  edges: RelationEdge[];
}

const CLOUD_PARTICLES = 72;
const EMERGENCE_SECONDS = 3.2;

const CLOUD_VERTEX = `
  attribute vec3 aOrigin;
  attribute vec4 aColor;
  attribute float aSize;
  attribute float aDelay;
  attribute float aSelected;
  uniform float uProgress;
  uniform float uScale;
  uniform float uPixelRatio;
  uniform float uTime;
  varying vec4 vColor;
  varying float vSelected;
  void main() {
    float local = clamp((uProgress - aDelay) * 2.4, 0.0, 1.0);
    float eased = 1.0 - pow(1.0 - local, 3.0);
    vec3 transformed = mix(aOrigin, position, eased);
    transformed.x += sin(uTime * 0.7 + aDelay * 19.0) * 0.025 * eased;
    transformed.y += cos(uTime * 0.6 + aDelay * 23.0) * 0.02 * eased;
    vec4 mv = modelViewMatrix * vec4(transformed, 1.0);
    gl_Position = projectionMatrix * mv;
    gl_PointSize = clamp(aSize * uScale * uPixelRatio * (0.78 + aSelected * 0.45) / max(1.0, -mv.z), 2.0, 110.0);
    vColor = aColor;
    vSelected = aSelected;
  }
`;

const CLOUD_FRAGMENT = `
  varying vec4 vColor;
  varying float vSelected;
  void main() {
    vec2 uv = gl_PointCoord * 2.0 - 1.0;
    float r2 = dot(uv, uv);
    if (r2 > 1.0) discard;
    // [修改内容→影响范围→验证方式] 柔化高斯边缘衰减（(1-r2) 边界归零）并略提不透明度，使云团更饱满可辨
    float gaussian = exp(-2.8 * r2) * (1.0 - r2);
    float alpha = min(1.0, gaussian * vColor.a * 1.45);
    vec3 color = mix(vColor.rgb, vec3(1.0), vSelected * 0.2);
    gl_FragColor = vec4(color, alpha);
  }
`;

const FLOW_VERTEX = `
  uniform float uPixelRatio;
  void main() {
    vec4 mv = modelViewMatrix * vec4(position, 1.0);
    gl_Position = projectionMatrix * mv;
    gl_PointSize = clamp(34.0 * uPixelRatio / max(1.0, -mv.z), 2.0, 7.0);
  }
`;

const FLOW_FRAGMENT = `
  uniform vec3 uColor;
  uniform float uOpacity;
  void main() {
    vec2 uv = gl_PointCoord * 2.0 - 1.0;
    float r2 = dot(uv, uv);
    if (r2 > 1.0) discard;
    gl_FragColor = vec4(uColor, exp(-3.5 * r2) * uOpacity);
  }
`;

function seeded(index: number, salt: number): number {
  const value = Math.sin(index * 127.1 + salt * 311.7) * 43758.5453123;
  return value - Math.floor(value);
}

/** Browser-only derived view. Canonical relations remain authoritative; no view state is written back. */
export class GaussianSplatRenderer {
  onSelect: (knowledgeId: string) => void = () => undefined;

  private canvas: HTMLCanvasElement;
  private scene = new THREE.Scene();
  private camera: THREE.PerspectiveCamera;
  private renderer: THREE.WebGLRenderer;
  private controls: OrbitControls;
  private cloud: THREE.Points | null = null;
  private relationLines: THREE.LineSegments[] = [];
  private flow: THREE.Points | null = null;
  private labels = new THREE.Group();
  private grid: THREE.GridHelper;
  private dust: THREE.Points;
  private resizeObserver: ResizeObserver;
  private raycaster = new THREE.Raycaster();
  private pointer = new THREE.Vector2();
  private pointerDown = new THREE.Vector2();
  private clock = new THREE.Clock();
  private startedAt = 0;
  private animationId = 0;
  private currentScene: SceneData | null = null;
  private currentSplats: SplatData[] = [];
  private particleOwners: string[] = [];
  private flowSegments: Array<{ from: THREE.Vector3; to: THREE.Vector3; phase: number }> = [];
  private selectedId: string | null = null;
  private density = 1;
  private dark = false;
  private center = new THREE.Vector3();
  private fittedDistance = 14;
  private disposed = false;

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    this.camera = new THREE.PerspectiveCamera(52, 1, 0.1, 200);
    this.camera.position.set(0, 3, 14);
    this.renderer = new THREE.WebGLRenderer({
      canvas,
      antialias: true,
      alpha: true,
      preserveDrawingBuffer: true,
      powerPreference: 'high-performance',
    });
    this.renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
    this.renderer.setClearColor(0x000000, 0);
    this.renderer.sortObjects = true;
    this.controls = new OrbitControls(this.camera, canvas);
    this.controls.enableDamping = true;
    this.controls.dampingFactor = 0.055;
    this.controls.minDistance = 3;
    this.controls.maxDistance = 42;
    this.controls.autoRotateSpeed = 0.45;
    this.raycaster.params.Points.threshold = 0.22;

    this.grid = new THREE.GridHelper(60, 60, 0xb7bfd3, 0xd6dbea);
    this.grid.position.y = -4.2;
    const gridMaterials = Array.isArray(this.grid.material) ? this.grid.material : [this.grid.material];
    gridMaterials.forEach((material) => {
      material.transparent = true;
      material.opacity = 0.2;
      material.depthWrite = false;
    });
    this.scene.add(this.grid);
    this.dust = this.createDust();
    this.scene.add(this.dust, this.labels);

    canvas.addEventListener('pointerdown', this.onPointerDown);
    canvas.addEventListener('pointerup', this.onPointerUp);
    this.resizeObserver = new ResizeObserver(this.resize);
    this.resizeObserver.observe(canvas);
    this.resize();
    this.animate();
  }

  private createDust(): THREE.Points {
    const positions = new Float32Array(600 * 3);
    for (let i = 0; i < 600; i += 1) {
      positions[i * 3] = (seeded(i, 1) - 0.5) * 54;
      positions[i * 3 + 1] = (seeded(i, 2) - 0.5) * 30;
      positions[i * 3 + 2] = (seeded(i, 3) - 0.5) * 54;
    }
    const geometry = new THREE.BufferGeometry();
    geometry.setAttribute('position', new THREE.BufferAttribute(positions, 3));
    const material = new THREE.PointsMaterial({
      color: 0x98a7ca,
      size: 0.025,
      transparent: true,
      opacity: 0.32,
      depthWrite: false,
    });
    return new THREE.Points(geometry, material);
  }

  private resize = () => {
    const width = Math.max(this.canvas.clientWidth, 1);
    const height = Math.max(this.canvas.clientHeight, 1);
    this.camera.aspect = width / height;
    this.camera.updateProjectionMatrix();
    this.renderer.setSize(width, height, false);
  };

  private onPointerDown = (event: PointerEvent) => {
    this.pointerDown.set(event.clientX, event.clientY);
  };

  private onPointerUp = (event: PointerEvent) => {
    if (!this.cloud || this.pointerDown.distanceTo(new THREE.Vector2(event.clientX, event.clientY)) > 5) return;
    const rect = this.canvas.getBoundingClientRect();
    this.pointer.set(
      ((event.clientX - rect.left) / rect.width) * 2 - 1,
      -((event.clientY - rect.top) / rect.height) * 2 + 1,
    );
    this.raycaster.setFromCamera(this.pointer, this.camera);
    const hit = this.raycaster.intersectObject(this.cloud, false)[0];
    const owner = hit?.index === undefined ? undefined : this.particleOwners[hit.index];
    if (owner) {
      this.selectSplat(owner);
      this.onSelect(owner);
    }
  };

  private clearObject(object: THREE.Object3D | null) {
    if (!object) return;
    this.scene.remove(object);
    if (object instanceof THREE.Points || object instanceof THREE.LineSegments) {
      object.geometry.dispose();
      const materials = Array.isArray(object.material) ? object.material : [object.material];
      materials.forEach((material) => material.dispose());
    }
  }

  private clearLabels() {
    this.labels.children.forEach((child) => {
      if (child instanceof THREE.Sprite) {
        child.material.map?.dispose();
        child.material.dispose();
      }
    });
    this.labels.clear();
  }

  loadScene(data: SceneData) {
    this.clearObject(this.cloud);
    this.relationLines.forEach((lines) => this.clearObject(lines));
    this.clearObject(this.flow);
    this.clearLabels();
    this.cloud = null;
    this.relationLines = [];
    this.flow = null;
    this.flowSegments = [];
    this.currentScene = data;
    this.currentSplats = data.splats;
    this.selectedId = null;
    this.startedAt = this.clock.getElapsedTime();
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) this.startedAt -= 10;
    if (data.splats.length === 0) return;

    const particleCount = data.splats.length * CLOUD_PARTICLES;
    const positions = new Float32Array(particleCount * 3);
    const origins = new Float32Array(particleCount * 3);
    const colors = new Float32Array(particleCount * 4);
    const sizes = new Float32Array(particleCount);
    const delays = new Float32Array(particleCount);
    const selected = new Float32Array(particleCount);
    this.particleOwners = new Array(particleCount);
    const cloudCenters = new THREE.Box3();

    data.splats.forEach((splat, nodeIndex) => {
      const center = new THREE.Vector3(...splat.center);
      cloudCenters.expandByPoint(center);
      const color = new THREE.Color(splat.rgba[0] / 255, splat.rgba[1] / 255, splat.rgba[2] / 255);
      for (let p = 0; p < CLOUD_PARTICLES; p += 1) {
        const index = nodeIndex * CLOUD_PARTICLES + p;
        const theta = seeded(index, 4) * Math.PI * 2;
        const cosPhi = seeded(index, 5) * 2 - 1;
        const sinPhi = Math.sqrt(1 - cosPhi * cosPhi);
        const radial = Math.pow(seeded(index, 6), 0.62) * (0.55 + Math.min(splat.score, 1) * 0.25);
        const offset = new THREE.Vector3(
          Math.cos(theta) * sinPhi * radial * 1.35,
          cosPhi * radial,
          Math.sin(theta) * sinPhi * radial * 1.35,
        );
        const finalPosition = center.clone().add(offset);
        positions.set(finalPosition.toArray(), index * 3);
        const outward = offset.clone().multiplyScalar(4.5).add(new THREE.Vector3(
          (seeded(index, 7) - 0.5) * 5,
          (seeded(index, 8) - 0.5) * 5,
          (seeded(index, 9) - 0.5) * 5,
        ));
        origins.set(center.clone().add(outward).toArray(), index * 3);
        const lightness = 0.86 + seeded(index, 10) * 0.28;
        colors[index * 4] = Math.min(color.r * lightness, 1);
        colors[index * 4 + 1] = Math.min(color.g * lightness, 1);
        colors[index * 4 + 2] = Math.min(color.b * lightness, 1);
        colors[index * 4 + 3] = (splat.rgba[3] / 255) * (0.72 + seeded(index, 11) * 0.26);
        sizes[index] = 0.12 + seeded(index, 12) * 0.13;
        delays[index] = Math.min(nodeIndex * 0.018 + seeded(index, 13) * 0.32, 0.65);
        this.particleOwners[index] = splat.knowledge_id;
      }
    });

    const geometry = new THREE.BufferGeometry();
    geometry.setAttribute('position', new THREE.BufferAttribute(positions, 3));
    geometry.setAttribute('aOrigin', new THREE.BufferAttribute(origins, 3));
    geometry.setAttribute('aColor', new THREE.BufferAttribute(colors, 4));
    geometry.setAttribute('aSize', new THREE.BufferAttribute(sizes, 1));
    geometry.setAttribute('aDelay', new THREE.BufferAttribute(delays, 1));
    geometry.setAttribute('aSelected', new THREE.BufferAttribute(selected, 1));
    geometry.computeBoundingSphere();
    const material = new THREE.ShaderMaterial({
      vertexShader: CLOUD_VERTEX,
      fragmentShader: CLOUD_FRAGMENT,
      uniforms: {
        uProgress: { value: 0 },
        uScale: { value: 950 * this.density },
        uPixelRatio: { value: Math.min(window.devicePixelRatio, 2) },
        uTime: { value: 0 },
      },
      transparent: true,
      depthWrite: false,
      depthTest: true,
      blending: THREE.NormalBlending,
    });
    this.cloud = new THREE.Points(geometry, material);
    this.cloud.frustumCulled = false;
    this.scene.add(this.cloud);
    this.buildRelations(data);
    this.buildLabels(data.splats);
    this.fitCamera();
  }

  private buildRelations(data: SceneData) {
    const centers = new Map(data.splats.map((splat) => [splat.knowledge_id, new THREE.Vector3(...splat.center)]));
    const linePositions: number[] = [];
    const byFamily = new Map<string, number[]>();
    data.edges.forEach((edge, edgeIndex) => {
      const pairs: Array<[string, string]> = [];
      if (edge.from_id && edge.to_id) {
        pairs.push([edge.from_id, edge.to_id]);
      } else {
        // Legacy shape: anchor on the relation id when it is visible, otherwise
        // connect the participants to each other.
        const anchor = centers.get(edge.relation_id);
        const members = edge.participants.map((participant) => participant.knowledge_id);
        if (anchor) {
          members.forEach((member) => pairs.push([edge.relation_id, member]));
        } else {
          for (let index = 1; index < members.length; index += 1) {
            pairs.push([members[0], members[index]]);
          }
        }
      }
      pairs.forEach(([fromId, toId], pairIndex) => {
        const from = centers.get(fromId);
        const to = centers.get(toId);
        if (!from || !to) return;
        linePositions.push(...from.toArray(), ...to.toArray());
        this.flowSegments.push({
          from,
          to,
          phase: seeded(edgeIndex * 17 + pairIndex, 21),
        });
        const family = edge.family ?? 'semantic';
        const bucket = byFamily.get(family) ?? [];
        bucket.push(from.x, from.y, from.z, to.x, to.y, to.z);
        byFamily.set(family, bucket);
      });
    });
    if (linePositions.length === 0) return;
    const palette: Record<string, number> = {
      dependency: 0x5b8def,
      causal: 0xd9a04a,
      conflict: 0xd96c78,
      structural: 0x9b87e0,
      semantic: 0x4fb6a5,
      evidential: 0x9aa4b8,
      temporal: 0xbf96d8,
      attribution: 0x8fa4a8,
      support: 0x6fbf73,
      layout: 0xb9bcc7,
    };
    for (const [family, positions] of byFamily) {
      if (positions.length === 0) continue;
      const geometry = new THREE.BufferGeometry();
      geometry.setAttribute(
        'position',
        new THREE.Float32BufferAttribute(positions, 3),
      );
      geometry.setDrawRange(0, 0);
      const material = new THREE.LineBasicMaterial({
        color: palette[family] ?? 0x8874cf,
        transparent: true,
        opacity: 0,
        depthWrite: false,
        blending: THREE.NormalBlending,
      });
      const lines = new THREE.LineSegments(geometry, material);
      this.scene.add(lines);
      this.relationLines.push(lines);
    }

    const flowGeometry = new THREE.BufferGeometry();
    flowGeometry.setAttribute('position', new THREE.BufferAttribute(new Float32Array(this.flowSegments.length * 3), 3));
    const flowMaterial = new THREE.ShaderMaterial({
      vertexShader: FLOW_VERTEX,
      fragmentShader: FLOW_FRAGMENT,
      uniforms: {
        uPixelRatio: { value: Math.min(window.devicePixelRatio, 2) },
        uColor: { value: new THREE.Color(this.dark ? 0xc4b4ff : 0x755ec8) },
        uOpacity: { value: 0 },
      },
      transparent: true,
      depthWrite: false,
      blending: this.dark ? THREE.AdditiveBlending : THREE.NormalBlending,
    });
    this.flow = new THREE.Points(flowGeometry, flowMaterial);
    this.scene.add(this.flow);
  }

  private buildLabels(splats: SplatData[]) {
    splats.slice(0, 8).forEach((splat) => this.addLabel(splat));
  }

  private addLabel(splat: SplatData) {
    const canvas = document.createElement('canvas');
    canvas.width = 512;
    canvas.height = 96;
    const context = canvas.getContext('2d');
    if (!context) return;
    context.font = '500 30px -apple-system, BlinkMacSystemFont, sans-serif';
    context.textAlign = 'center';
    context.textBaseline = 'middle';
    context.fillStyle = this.dark ? 'rgba(233,235,244,.82)' : 'rgba(44,50,70,.72)';
    const title = splat.title.length > 24 ? `${splat.title.slice(0, 23)}…` : splat.title;
    context.fillText(title, 256, 48, 480);
    const texture = new THREE.CanvasTexture(canvas);
    texture.colorSpace = THREE.SRGBColorSpace;
    const material = new THREE.SpriteMaterial({ map: texture, transparent: true, depthTest: false, opacity: 0.82 });
    const sprite = new THREE.Sprite(material);
    sprite.position.set(splat.center[0], splat.center[1] + 0.78, splat.center[2]);
    sprite.scale.set(2.7, 0.5, 1);
    this.labels.add(sprite);
  }

  private fitCamera() {
    if (this.currentSplats.length === 0) {
      this.center.set(0, 0, 0);
      this.fittedDistance = 14;
    } else {
      const box = new THREE.Box3();
      this.currentSplats.forEach((splat) => box.expandByPoint(new THREE.Vector3(...splat.center)));
      box.getCenter(this.center);
      const size = box.getSize(new THREE.Vector3());
      // [修改内容→影响范围→验证方式] 收紧远景留白，让知识云在舞台中央占据更饱满视野
      this.fittedDistance = Math.max(5.5, size.length() * 0.98 + 2.6);
    }
    this.controls.target.copy(this.center);
    this.camera.position.set(this.center.x, this.center.y + this.fittedDistance * 0.2, this.center.z + this.fittedDistance);
    this.camera.lookAt(this.center);
    this.controls.update();
  }

  private animate = () => {
    if (this.disposed) return;
    this.animationId = requestAnimationFrame(this.animate);
    const elapsed = this.clock.getElapsedTime();
    const progress = Math.min((elapsed - this.startedAt) / EMERGENCE_SECONDS, 1);
    if (this.cloud) {
      const material = this.cloud.material as THREE.ShaderMaterial;
      material.uniforms.uProgress.value = progress;
      material.uniforms.uTime.value = elapsed;
    }
    if (this.relationLines.length > 0) {
      const reveal = THREE.MathUtils.clamp((progress - 0.32) / 0.55, 0, 1);
      this.relationLines.forEach((lines) => {
        const segmentCount = lines.geometry.getAttribute('position').count / 2;
        lines.geometry.setDrawRange(0, Math.floor(segmentCount * reveal) * 2);
        (lines.material as THREE.LineBasicMaterial).opacity = reveal * 0.38;
      });
    }
    if (this.flow) {
      const reveal = THREE.MathUtils.clamp((progress - 0.55) / 0.35, 0, 1);
      const positions = this.flow.geometry.getAttribute('position') as THREE.BufferAttribute;
      this.flowSegments.forEach((segment, index) => {
        const t = (elapsed * 0.16 + segment.phase) % 1;
        const point = segment.from.clone().lerp(segment.to, t);
        const lift = Math.sin(t * Math.PI) * 0.22;
        positions.setXYZ(index, point.x, point.y + lift, point.z);
      });
      positions.needsUpdate = true;
      (this.flow.material as THREE.ShaderMaterial).uniforms.uOpacity.value = reveal * 0.9;
    }
    this.labels.children.forEach((label) => {
      (label as THREE.Sprite).material.opacity = Math.max(0, (progress - 0.55) * 1.6) * 0.82;
    });
    this.controls.update();
    this.renderer.render(this.scene, this.camera);
  };

  selectSplat(knowledgeId: string) {
    this.selectedId = knowledgeId;
    if (!this.cloud) return;
    const attribute = this.cloud.geometry.getAttribute('aSelected') as THREE.BufferAttribute;
    this.particleOwners.forEach((owner, index) => attribute.setX(index, owner === knowledgeId ? 1 : 0));
    attribute.needsUpdate = true;
    const selected = this.currentSplats.find((splat) => splat.knowledge_id === knowledgeId);
    if (selected && !this.labels.children.some((label) => label.userData.knowledgeId === knowledgeId)) {
      this.addLabel(selected);
      this.labels.children[this.labels.children.length - 1].userData.knowledgeId = knowledgeId;
    }
  }

  replayEmergence() {
    this.startedAt = this.clock.getElapsedTime();
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) this.startedAt -= 10;
  }

  resetCamera() { this.fitCamera(); }
  setAutoRotate(enabled: boolean) { this.controls.autoRotate = enabled; }
  setEdgesVisible(visible: boolean) {
    this.relationLines.forEach((lines) => {
      lines.visible = visible;
    });
    if (this.flow) this.flow.visible = visible;
  }
  setDensity(value: number) {
    this.density = value;
    if (this.cloud) (this.cloud.material as THREE.ShaderMaterial).uniforms.uScale.value = 950 * value;
  }

  setTheme(theme: 'light' | 'dark') {
    this.dark = theme === 'dark';
    (this.dust.material as THREE.PointsMaterial).color.set(this.dark ? 0x7282b5 : 0x98a7ca);
    (this.dust.material as THREE.PointsMaterial).opacity = this.dark ? 0.45 : 0.28;
    this.relationLines.forEach((lines) => {
      const material = lines.material as THREE.LineBasicMaterial;
      material.opacity = this.dark ? 0.34 : 0.3;
    });
    if (this.flow) (this.flow.material as THREE.ShaderMaterial).uniforms.uColor.value.set(this.dark ? 0xc4b4ff : 0x755ec8);
    if (this.currentScene) this.buildLabelsAfterClear(this.currentScene.splats);
  }

  private buildLabelsAfterClear(splats: SplatData[]) {
    this.clearLabels();
    this.buildLabels(splats);
    if (this.selectedId) {
      const selected = splats.find((splat) => splat.knowledge_id === this.selectedId);
      if (selected) this.addLabel(selected);
    }
  }

  capture(): string | null {
    const background = this.scene.background;
    this.scene.background = new THREE.Color(this.dark ? 0x111218 : 0xf5f6fb);
    this.renderer.render(this.scene, this.camera);
    const result = this.canvas.toDataURL('image/png');
    this.scene.background = background;
    return result;
  }

  dispose() {
    this.disposed = true;
    cancelAnimationFrame(this.animationId);
    this.resizeObserver.disconnect();
    this.canvas.removeEventListener('pointerdown', this.onPointerDown);
    this.canvas.removeEventListener('pointerup', this.onPointerUp);
    this.controls.dispose();
    this.clearObject(this.cloud);
    this.relationLines.forEach((lines) => this.clearObject(lines));
    this.clearObject(this.flow);
    this.clearLabels();
    this.renderer.dispose();
  }
}
