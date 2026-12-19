# @vcad/viewer

vcad's WebGPU path tracer in a browser, as two static files:

- `dist/viewer.js`: one ES module, no imports, no bundler needed
- `dist/viewer_bg.wasm`: fetched by `viewer.js` from beside itself

It traces a *baked scene*: triangle and BVH slabs packed ahead of time, plus a
`scene.json` that says how the links hang together. There is no kernel in the
bundle; nothing is tessellated in the browser. Moving a joint, changing the
colourway or mounting a tool rewrites a few hundred bytes of one GPU buffer.

```html
<canvas id="arm" style="width: 100%; aspect-ratio: 6 / 5"></canvas>
<script type="module">
  import { supported, createViewer } from '/viewer/viewer.js';
  if (await supported()) {
    const viewer = await createViewer(document.getElementById('arm'), {
      scene: '/scenes/lymb/pro/scene.json',
      colorway: 'black',
      tool: 'gryp',
    });
    viewer.on('settled', () => console.log('picture is done'));
  }
</script>
```

## API

| | |
|---|---|
| `supported(): Promise<boolean>` | True only if WebGPU is there *and* an adapter and a device come up *and* the tracer's pipeline builds on it. The first call on a machine compiles the shader; call it early. |
| `createViewer(canvas, { scene, colorway?, tool?, orbit?, grab?, fit?, fitMargin?, studio?, studioExposure?, hdr?, raster?, trace?, denoise? }): Promise<Viewer>` | `scene` is the URL of a `scene.json`. `studio`: `'dark'` or `'light'` for the studio look (below); omitted, the scene's own `look`. `studioExposure` (default `0.3` dark, `0.5` light) scales the studio's panels; `1` is the Blender match, which presses a white colourway flat and greys a black one. `hdr` (default `'auto'`): on a display that reports `(dynamic-range: high)`, an extended-range canvas whose highlights reach past SDR white (headroom 2); `false` keeps SDR, a number sets the headroom. `orbit` (default `true`): pointer or touch drag orbits about the scene's target, clamped in elevation; no zoom, no pan. `grab` (default `false`): a press within 56 CSS px of the tool picks it up, and dragging moves the arm after it (IK, below). `raster` (default `true`): draw every frame with the raster tier, moving or still; `false` traces them all. `trace` (default `false`): with the raster tier, have the tracer take over at rest (below). `denoise` (default `true`): denoise traced frames. `fit` (default `'scene'`): `'product'` frames the arm and its shown tool, posed as they are now, as large as the canvas allows whatever its shape: it refits as joints, the view, the tool or the canvas change, easing there (backing off fast, closing in slowly) so posing never pumps the camera, `fitMargin` (default `0.06`) of the frame clear on each side; `'scene'` keeps the scene's camera, backing off on a canvas narrower than the scene's aspect. Rejects if WebGPU, the device or the scene fails. |
| `viewer.setColorway(id)` | One of the scene's `colorways`. |
| `viewer.setVariant(id)` | One of the scene's `variants` (or `null`): a comparison material table baked beside each colourway as `<colourway>~<id>`, drawn in its place while set; a colourway without that variant draws as itself. Also taken from `opts.variant`, or the page's `?variant=` when that is absent. |
| `viewer.setFinish(material, value, colorway?)` | A material's surface finish in the raster tier, live: positive a moulded grain (`1` full), negative turned (`-1` full: the highlight drawn out across grooves round the nearest joint axis), `0` smooth, clamped to ±2. Sets `colorway` (an id or a list), or every colourway when left out; returns the shown colourway's finish. `viewer.getFinish(material)` reads it. The tracer ignores finishes. |
| `viewer.setTool(id \| null, { arm? })` | One of the scene's `tools`, or `null` for the bare flange. The tool's chunk is fetched the first time it is asked for; the arm is not refetched. `arm`: an extra arm's id (below). |
| `viewer.loadScene(url): Promise<boolean>` | Swap the scene, keep the camera (and the colourway and tool, where the new scene has them). Never rejects: `false` plus a non-fatal `error` event if the scene could not be loaded, and the old one stays up. |
| `viewer.setStudio('dark' \| 'light' \| null)` | Switch the studio look, or `null` for the scene's own. |
| `viewer.setView(azimuthDeg, elevationDeg)` | Elevation is clamped to the scene's range. |
| `viewer.setJoint(name, degrees, { arm? })` | Clamped to the joint's range in the manifest. `name` is the joint's full name (`J2_sho_pitch`) or its prefix (`J2`). A sliding joint (`slides` in `scene.json`, the gryp's `'jaw'`) by its name, in its own unit (mm). |
| `viewer.getPose({ arm? })` | `{ view: [azimuth, elevation], joints: { J1: deg, … } }`: the camera's direction and each joint's angle (degrees, keyed by the short name `setJoint` takes), read live, so mid-motion too. For an extra arm also `place: { position, rotation }`, its base frame. |
| `viewer.setFit(mode)` | `'product'` or `'scene'`, as the `fit` option. |
| `viewer.setFitInset({ left, right })` | CSS px at the canvas's sides the 'product' fit keeps the arm out of, for page text over a full-bleed canvas: the arm is framed in the band between them (less `fitMargin`). Also the `fitInset` option. `0, 0` (the default) is the plain symmetric fit. |
| `viewer.play(name = 'showcase'): boolean` | Start a motion loop: the arm eases between poses (offsets from the baked pose, pulled back until the tool stays in frame) and holds each for about 3 s, long enough to settle sharp. `false` under `prefers-reduced-motion`. Pauses while the tool is held, for 3 s after it is let go, while the tab is hidden and while the canvas is offscreen. |
| `viewer.stop()` | Stop the loop where it is. `setJoint` stops it too: a pose the page sets wins. |
| `viewer.setBench(on = true, { color?, strength?, feather?, ms? })` | A faint desk top under the arm in the studio look: it catches the arm's shadow and fades out toward its edges (no visible rectangle). `color` is hex or `[r, g, b]`; the theme's own by default. `strength` 0..1, `feather` mm, `ms` the fade (450). |
| `viewer.setScaleRef(id \| null, { at? })` | One prop beside the base for scale, fading in and out: any of the scene's props (below); `'mug'`, built in, is Ø82 × 95 mm in a neutral glaze. `at`: `[x, y]` mm on the floor from the base's axis. |
| `viewer.setReach(radiusMm \| 'auto' \| null, { color?, opacity?, soft?, center?, fit?, ms? })` | A see-through hemisphere about J2's axis (`center`: a joint name or `[x, y, z]` mm), fading in over `ms` and out on `null`. The radius is a design figure the page passes; `'auto'` reads the scene's `reach` if it has one. `soft`: mm it fades in over above the floor (60). `fit: true` keeps the whole shell in the 'product' framing. |
| `viewer.setFitScale(mmPerPx \| 'auto' \| null, scenes = [])` | True scale for the 'product' fit. A number holds that many mm per CSS px at the framing's centre (a floor: the camera still backs off rather than clip). `'auto'` frames the union of every scene loaded since plus `scenes` (scene.json URLs), posed alike and with all their tools, so Mini / Pro / Max share one scale and the largest never clips. Also the `fitScale` / `fitScenes` options. `viewer.getFitScale()` reads mm per px as drawn. |
| `viewer.setExplode(t)` | `t` 0..1, the exploded view, set straight from scroll (no motion of its own; `0` is exactly the assembled arm). The base stays on the floor; every joint opens the same modest gap, each link sliding away from its parent's body. Each motor can the scene bakes as its own instance (`actuator`) slides out along its joint's axis, clear of its link and the links either side: toward the camera, or, for a can on the chain's line (J1, the roll joints), into its joint's gap, opened wider to hold it. The scale reference fades out by `t = 0.3`. The 'product' fit follows `t` with no lag, inside `fitInset`. The tool can't be grabbed while `t > 0`. |
| `viewer.getParts(): { name, joint, model }[]` | The actuators to label: the scene's `actuators` (`"J1 RS04"`, its joint, its motor) when it lists them, else one per joint named by its short name, `model` null. |
| `viewer.partScreen(name): [x, y, r] \| null` | Where a part is in CSS px within the canvas: its centre, and for a motor can its radius on screen (`0` otherwise), so a leader line can start at the can's edge. `name` is an actuator from `getParts()` (its can when the scene bakes one, else its joint's axis), a joint (`'J2'`), an instance or a link. Follows the pose, the explode and the camera; null if behind the eye. |
| `viewer.partDepth(name): number \| null` | How far the part is from the eye along the view, mm: smaller is nearer, so nearer labels can win. |
| `viewer.swapTool(id \| null, { ms = 1400 }): Promise<boolean>` | A lens-mount change: the mounted tool turns −45° about its axis, backs off along it and fades; the new one comes in, turns +45° and seats. Resolves `true` when seated, `false` if it couldn't load or a later `setTool` / `swapTool` / `loadScene` took over. Never rejects. Under reduced motion or in a hidden tab it is `setTool`. |
| `viewer.toolPose({ arm? })` | `{ position, axis, slides }`: the tool centre point (the scene's `tools[id].tcp`, between the gryp's pads; else the grab point) in world mm, the tool's axis out of the flange, and per sliding joint of the shown tool the world direction its first moving part goes as the value rises. |
| `viewer.solveTool(position, { axis = [0, 0, -1], from?, arm? })` | Joint angles (degrees, by short name) that put the grip point at `position` with the tool's axis along `axis`, solved from the pose now (or `from`, a `getPose().joints`). Not applied. `{ joints, error, tilt }`: mm and degrees short of it, so an unreachable point says so. |
| `viewer.moveTool(position, { axis = [0, 0, -1], ms = 1200, arm? }): Promise<boolean>` | The grip point eased along a straight line to `position`, the tool's axis held the whole way (a carried prop stays level). Stops the motion loop. `false` if a later `moveTool` / `setJoint` / `loadScene` took over or the arm couldn't follow. |
| `viewer.placeProp(id, { at: [x, y], yaw?, z? } \| null)` | Stand a prop on the floor at `at` mm, turned `yaw` degrees (0: a mug's handle along +x); `null` takes it away. Fades in and out. Raster tier only. |
| `viewer.loadProp(id, url): Promise<boolean>` | Add a prop from a GLB (plain glTF 2.0, Y up, metres, its foot's centre at the origin) for this scene and later ones. Props share a fixed room in the raster tier, 8192 triangles in 8 materials together: one that does not fit is left out with a `console.warn` and `false` (the others still draw). |
| `viewer.grabProp(id, { arm? }): boolean` | Fix a shown prop to the tool exactly where it is now (close the jaws on it first): it rides with the tool, no jump. |
| `viewer.releaseProp(): id \| null` | Let go: the prop stays exactly as posed (set it down first); one left above the floor eases down onto it, level. |
| `viewer.propPose(id)` | `{ position, rotation, carried, shown }`: the prop's foot centre (mm) and 3×3 row-major rotation. |
| `viewer.addArm(id, url, { at?, yaw?, frame?, mount?, body?, tool?, colorway?, joints?, hide? }): Promise<boolean>` | A second (third, …) arm from a baked scene (the same one or another), standing beside the first: below. |
| `viewer.addBody(id, url, opts?): Promise<boolean>` | A static body (a baked scene with no joints, say Rose) placed as `addArm`, to mount arms on. |
| `viewer.removeArm(id): boolean` | Take an extra arm or body away. |
| `viewer.getArms()` | `[{ id, kind: 'arm' \| 'body', url, tool, mounts }]`. |
| `viewer.placeArm(id, place, { ms = 0, lift = 0, joints?, hide? }): Promise<boolean>` | Move an extra arm's base to `place` (as `addArm`'s options), easing over `ms`: below. |
| `viewer.bodyMount(id \| 'main', name)` | `{ position, rotation, pose }`: where a body's mount is in the world now (rotation 9 numbers, row-major: the arm base frame's axes), and the joints its scene suggests for an arm there. |
| `viewer.toolScreen(): [x, y] \| null` | The grab point in CSS px within the canvas, for placing a "drag me" hint. |
| `viewer.resize()` | Re-read the canvas's CSS size. A `ResizeObserver` already calls it; this is for the cases one misses. |
| `viewer.destroy()` | Stop, drop listeners and GPU resources. |
| `viewer.on('ready' \| 'settled' \| 'error' \| 'interact' \| 'grab' \| 'release', fn)` | `ready`: the first frame of the current scene is on the canvas (again after each `loadScene`; a listener added late still hears it). `settled`: the picture is done. `interact`: the first press on the canvas (once). `grab` / `release`: the tool was picked up / let go. Returns a function that removes the listener. |

Behaviour worth knowing:

- **Draw, then stop.** Each change is drawn once by the raster tier
  (below); 100 ms after the last change `settled` fires and nothing more is
  scheduled until the next change, so a still picture is exactly the last
  moving frame. With `trace: true` the tracer takes over at rest instead,
  emits `settled` once its frames have fully replaced the raster one, and
  stops at 96 samples. A stream of changes (a joint on a slider) is
  treated like a drag. Nothing moves on its own unless `play()` is called,
  and `play()` refuses under `prefers-reduced-motion`.
- **Grabbing** solves damped least squares over every actuated joint but the
  tool roll, toward the point under the finger in the plane facing the camera,
  keeping the tool's axis where it was when grabbed and drawing each joint
  softly toward the baked pose so the arm stays natural. It is clamped to the
  joint ranges and kept above the desk. A touch that starts on the tool does
  not scroll the page; one that starts elsewhere still does.
- **The studio look** is the shop's product-photo look, the same one
  `studio-stills` renders: the product on the page colour (`#0b0907` dark,
  `#f3eee4` light, exactly, at every pixel the product and its shadow leave
  alone), lit by a key, a top light, a muni-orange rim and a cool rim that
  turn with the camera, a dim room fill in the page colour, AgX (the raster
  adds a contrast look, Blender's Punchy power with milder saturation, so a
  dark colourway reads dark), and a floor
  that is only its shadow, fading out round the base (which still bounces
  light back up, as Cycles' catcher does). Sharp CAD edges are shaded as if
  rounded to 0.6 mm and roughness wanders ±0.04, as in the Blender studio.
  The desk is hidden.
  The rig is sized from the product's rest bounds, so it holds still while
  the arm moves. Defined once in `crates/vcad-viewer-wasm/src/studio.rs`.
- **Every frame is rasterized.** Each frame (a drag, a grab, a joint, the
  motion loop, the picture at rest) is drawn by a raster tier at
  the canvas's own resolution with 4× MSAA: the same baked triangles, poses
  and colourway, lit by the studio's own panels (GGX from the nearest point of each
  panel, so a satin surface shows the softbox's shape; diffuse wrapped
  round the terminator on pale materials, as light scattered inside a
  white plastic comes out), a bounce term fitted to the traced frame's mean
  luminance, AgX, and shadows: on the floor, the product flattened from
  each panel, keeping its blocker's height, and blurred into a pyramid read
  at the penumbra width that height gives (sharp at contact, softening with
  height); on the product, half-size screen-space ambient occlusion and
  soft shadow maps from the key and overhead panels. Measured at about
  3.8 ms a frame at 1920×1600 on an M-series Mac, against 3.4 ms with the
  floor-only shadow. It has no inter-reflection, bevel or grain. `crates/vcad-viewer-wasm/src/raster.rs`.
- **With `trace: true`, at rest the light comes first.** 100 ms after the last change the
  tracer starts at half the canvas's size (a quarter of the cost a
  sample), and each band it finishes is shown as light laid onto the sharp
  raster frame: the difference between the trace and a raster frame drawn
  at the trace's size is upsampled onto the full-size raster frame, each
  trace texel weighted by how much its raster texel looks like the sharp
  pixel, so light does not bleed across an edge (`TRANSFER_WGSL` in
  `raster.rs`). Its share starts after the first sample and is all of it
  by 4, and it is traced on to 8. Measured on the Pro (1920×1600) as 16 px
  blocks against the picture 13 full-size samples in: the light shows from
  0.2 s, 98 % of blocks are within 4 levels (in 255) of that picture by
  0.43 s, all of them by 0.75 s in the light studio and 1.9 s in the dark,
  and the worst dip below both the raster frame and the end is 4 levels.
- **Few samples, unbiased.** Two things made a few-sample trace read dark,
  and so made the shading dip and come back as the light took over. Still
  frames now draw white noise: kosm's blue-noise pattern scrambles its
  Sobol points alike for every pixel, so at a few samples neighbouring
  pixels share their error and an area read about 10 % dark until some ten
  samples in (three with white noise). And the denoiser filters in linear
  light: it decodes the tracer's tone-mapped picture (kosm's AgX inverted),
  filters, and encodes again, because an average taken after the concave
  tone curve reads darker than the light it averages, most at one sample.
- **Then the full-size trace refines it.** At the canvas's own resolution,
  in horizontal bands of about 0.4 MP (about 45 ms each, so a drag that
  starts mid-trace waits for one band, not a frame). Every band from the
  second sample on is shown as it lands, laid over the lit frame by
  ((samples − 1) / 5)^1.5, so the picture slides on rather than stepping.
  From 6 samples it is the trace alone and `settled` fires, about 3 s after
  the last change; it refines on to 96.
- **The tracer's budget.** On an M-series Mac a pixel-sample costs about
  110 ns whatever the path depth (1 to 6 bounces measured the same), so a
  960×800 frame of one sample is about 84 ms: too slow for motion at any
  useful size, which is why motion is rasterized.
- **Without the raster tier** (`raster: false`, demo: `?noraster`) motion is
  traced: fresh 2-sample frames, denoised, sized to stay near 26 ms; then a
  16-sample settle (about 0.6 s, shown from its 5th pass) and a refine at the
  largest size whose pass costs about 200 ms, shown from 8 samples and on to
  256 (`stats.refineSize`).
- **Every traced frame is denoised.** Every traced frame shown goes through an edge-aware
  à-trous filter first (three 5×5 iterations, in linear light),
  guided by the tracer's primary hits: taps never cross a change of part,
  floor or backdrop, a turned normal or a depth step. Its luminance
  tolerance shrinks as 1/√samples. Backdrop pixels pass through, so the
  page colour is exact. `denoise: false` (demo: `?nodenoise`) shows the
  bare average. A pixel on an edge keeps its own average more and more
  from 6 samples, wholly from 18, so settled edges stay anti-aliased; before
  that edges are mostly noise and are filtered within their own surface
  like the rest, then an anti-aliasing pass blends each edge pixel with its
  3×3. A ramp, not a switch, so a refining picture never steps.
- **Settling drops sparkle.** A settling average drops sparkle as it lands: a sample brighter than 16 times its
  pixel's running mean is scaled down to that (kosm's outlier cap; on the
  stills this removes 70-90 % of the specks for mean ΔE under 0.1).
- **HDR** (`hdr`, above): the picture is the SDR one, in linear values,
  with what the tone curve pressed against white lifted into the display's
  headroom, only where the product covers the pixel; the page colour stays
  exact.
- **After `createViewer` resolves nothing throws.** `setTool`, `loadScene`,
  and the rest report problems as `error` events. The event's payload is an
  `Error` with a boolean `fatal`: `true` means the device is gone and the
  canvas has been left blank (make a new viewer); `false` means the call
  failed and the picture is as it was (a tool chunk that 404s, say).
- An unknown colourway, tool or joint name is a `console.warn` and no change.
- The canvas gets `touch-action: pan-y`, so a vertical swipe still scrolls the
  page and a horizontal one orbits.
- `viewer.stats` (not part of the contract) holds what the loop last
  measured: draft pass time and size, settle time and size.

### More than one arm

An extra arm is another baked scene packed into the same picture: its BVH
and triangles go into the slabs behind the first scene's (child indices,
triangle, instance and material words moved along), its links behind the
first's, so both tiers draw it and the wasm is unchanged. Each extra part has
an `id`; `'main'` (or no `arm`) is the scene `createViewer` loaded.

```js
await viewer.addArm('b', 'scenes/lymb/pro/scene.json', { at: [880, 0, 0], yaw: 180, tool: 'knub' });
viewer.setJoint('J2', -30, { arm: 'b' });
await viewer.moveTool([440, -100, 340], { arm: 'b', axis: [-0.71, 0, -0.71] });
```

- **Where it stands.** `at: [x, y, z]` mm and `yaw` degrees about Z; or
  `frame: { position, rotation }` (rotation 3 rows or 9 numbers, the arm base
  frame's axes in the world); or `mount: '<name>'` (+ `body`, an extra body's
  id or `'main'`; omitted, the first body that has that mount). `tool`,
  `colorway` (the arm's own; else the shown colourway where it has it),
  `joints` (degrees by short name, sliding joints in their unit) and `hide`
  (instance names not drawn, say `['base', 'base-J1']` inside a shoulder) are
  optional.
- **Posing.** `setJoint`, `getPose`, `toolPose`, `solveTool`, `moveTool`,
  `setTool` and `grabProp` take `{ arm: id }`. Each arm has its own motion:
  a `moveTool` on one does not stop the other.
- **Framing.** The 'product' fit, `setFitScale`, the studio rig and the bench
  take every arm and body in.
- **`placeArm(id, place, opts)`** moves the base frame along the shortest
  rotation and a straight line, lifted `lift` mm at the middle (an arc, so it
  swings over things), while the joints ease to `opts.joints` (for a mount,
  the scene's suggested `pose` when omitted). The arm is drawn whole while it
  travels; `hide` is applied once it lands. Resolves `true` there, `false` if
  a later `placeArm`, `moveTool` or `setJoint` on that arm took over.
- **Mounts** are a scene's `mounts` (below): `{ "<name>": { origin, rotation,
  pose? } }`, the arm base frame on that body. `scripts/bake_static.mjs`
  bakes a body (say Rose) from a GLB with them.
- **Primary only, for now:** grabbing with the pointer, `play`, `swapTool`,
  the exploded view and the part labels. Extras survive `loadScene` (they are
  repacked behind the new scene); `removeArm` them first if not wanted.

Demos: `demo/duet.html` (two Pros across a bench; the first picks a can and
holds it up, the second works on its top) and `demo/rose.html` (Rose's body,
a Pro beside her flown onto her left shoulder and back).

**Stage overlays** (bench, scale reference, reach shell, swap fade) are drawn by
the raster tier only; while any of the first three is on, `trace: true` holds
the tracer off so the still matches what the page shows. The exploded view and
the swap's offsets are in the rig, so the tracer draws them too. All of them are off by
default, so a page that doesn't call them draws exactly what it did before.

## Scene format

`scene.json` (`format: "vcad-viewer-scene"`, `version: 1`), millimetres, Z up:

| key | |
|---|---|
| `slabs.nodes`, `slabs.triangles` | `{ url, bytes, capacity, stride, filter }`. The file holds the first `bytes` of the slab; `capacity` is the size with every tool loaded. Files are gzip (sniffed by magic, so a host that already sets `Content-Encoding` works too); `filter: "shuffle"` means the bytes are transposed by `stride` (byte 0 of every record, then byte 1, ...), which is what makes float records compress. |
| `links` | `{ name, parent, origin, joint?, axis?, range? }`: each joint turns its link about `axis` through `origin`, both in the rest pose, and the chain composes parent first. |
| `joints` | `{ name, link, range: [lo, hi] degrees, value }`; `value` is the pose the scene opens in. |
| `instances` | `{ name, link, root, bounds, tool? }`: one BLAS each. `tool: "<id>"` shows only while that tool is mounted, `tool: null` only while none is. |
| `materials`, `colorways`, `defaultColorway`, `variants?` | Material names, and per colourway one row per material: `[r, g, b, metallic, roughness, clearcoat, clearcoat_roughness, finish]` (linear). `finish` is raster-only and the tracer ignores it. A positive value (1 full) gives a fine moulded grain, fixed to the part and faded out where it would be finer than a pixel. A negative value makes the surface turned (-1 full): its highlight is drawn out across grooves that run round the nearest joint axis, both on barrels and on faced ends. |
| `actuators?` | `{ name, joint, model }`: the motor at each joint (`"J1 RS04"`), for labels. An instance with `actuator: "<name>"` is that actuator's own geometry and slides along its joint's axis in the exploded view. |
| `reach?` | A design reach radius in mm for `setReach('auto')`. |
| `tools` | `{ id: { nodes, triangles } }`, each `{ url, bytes, offset, stride, filter }`: bytes to write into the slab at `offset`. |
| `mount` | The tool mount: `{ link, origin, rotation }`, the frame a tool's geometry was placed in on that link. |
| `camera` | `{ target, distance, fov, aspect, azimuth, elevation, elevationRange }` |
| `look` | Backdrop gradient, area lights, path depth, firefly clamp. |
| `mounts?` | `{ "<name>": { origin: [x, y, z] mm, rotation: 3 rows, pose?: { J1: deg, … } } }`: where an arm's base frame goes on this body (`addArm` / `placeArm` with `mount`), and the joints to hold there. |

The slabs are the tracer's own GPU layout (`vcad-kernel-raytrace`'s
`GpuScene::instanced`): 48-byte BVH nodes, with a header and two records per
instance at the front, and 64-byte triangles. The header's spare word is the
*material base*, added to every triangle's material index, which is how a
colourway is one 48-byte write.

## Building

```bash
node packages/viewer/scripts/build.mjs                      # -> packages/viewer/dist
node packages/viewer/scripts/build.mjs --copy-to DIR        # and copy both files into DIR
```

Needs `wasm-pack` and the wasm32 target. The script refuses to ship if a
kernel crate has crept into the wasm crate's dependency tree. `dist/` is not
checked in.

## Baking

A scene is baked in two steps: something that knows the model writes triangle
soup per rigid link, and `bake_instanced` (an example in
`vcad-kernel-raytrace`) packs it.

```bash
cargo build --release -p vcad --bin vcad
cargo build --release -p vcad-kernel-raytrace --features gpu --example bake_instanced
```

`bake_instanced DIR` reads `DIR/parts.txt`:

```
instance base
mesh base-0.tri 0        # file, material index
mesh base-1.tri 3
instance turret
...
```

where a `.tri` file is little-endian `f32`, 18 per triangle (three corners,
then a shading normal per corner). It writes `nodes.bin`, `triangles.bin` and
`layout.txt` (where each instance's BLAS and triangles landed). A BLAS that
comes out deeper than the shader's 64-entry stack is split into two instances.

The Lymb arms are baked by `arm/viewer/bake_lymb.py` in the `rose` repo, next
to the arm and tool generators. It calls this repo's `vcad` CLI and
`bake_instanced` as tools (`VCAD_REPO=<this checkout>`).

A static body (no joints) is baked from a GLB by `scripts/bake_static.mjs`:

```bash
vcad export full.loon full.glb                                  # mm, Z up
node packages/viewer/scripts/bake_static.mjs full.glb packages/viewer/scenes/rose \
  --loon full.loon --drop '_(la|ra)_i$' --mounts mounts.json --name rose
```

`--loon` gives each part its material (the export does not carry them),
`--drop` leaves nodes out (Rose's own arms), `--mounts` is copied into
`scene.json`'s `mounts`. One instance per material.

### What a scene can say besides its links

- `slides`: sliding joints, `[{ name, unit, range, value, moves: [{ instance,
  axis }] }]`. Each named instance (packer splits `name#1` included) moves
  `axis` (its link's rest frame, per unit of the joint) times the joint's
  change from `value`, as baked. `setJoint(name, v)` drives it, `getPose()`
  reports it with the other joints. A viewer older than this ignores them.
- `tools[id].tcp`: the tool centre point in the tool link's rest frame
  (`toolPose`, `solveTool`, `moveTool` work on it).
- `props`: `{ id: { url } | { builtin } }`, GLBs beside `scene.json` (plain
  glTF 2.0, Y up, metres, the foot's centre at the origin); `'mug'` is the
  built-in. A scene without `props` gets the mug.

## Stills

`studio-stills` renders the shop's product images from the same scene, rig
and tone, natively (Metal/Vulkan via wgpu), so the stills and the live
viewer are one look:

```bash
cargo run --release -p vcad-viewer-wasm --features stills --bin studio-stills -- \
  <scene dir> <out dir> --tool knub --shots hero,front,side,top,detail \
  --themes dark,light --samples 256 --width 1800
```

Per shot and theme: `<shot>-<theme>.png` (16-bit, already over the page
colour) and `<shot>-<theme>.webp` (q88, through `cwebp`). Cameras follow the
shop's rules (angles from the base yaw, 36 mm sensor, 6:5, the product
filling 84 % of the limiting side; `detail` fits the tool end).
`--match viewer` uses the scene's viewer camera instead, for side-by-sides.
The mean is denoised, guided by albedo and normal: `--denoise auto` (the
default) uses Intel Open Image Denoise when a copy is installed (`$VCAD_OIDN`,
Homebrew's, or Blender's) and kosm's à-trous otherwise; `oidn`, `atrous` and
`off` choose. With OIDN, 16 samples are close to Blender's 128.

Look regression: `--check <dir>` compares each still with the approved one
of the same name in `<dir>` (the PNGs an approved run wrote) and exits 1 if
the look moved: both box-filtered to a 48-cell grid, compared in CIELAB,
failing past a mean ΔE of 0.6 or a 99th-percentile cell of 2.5 (`--max-de
0.6,2.5`). Run it at 64 spp with `--denoise off`, so it does not depend on
which denoiser a machine has. Measured on one Mac, it passes an unchanged
look (p99 ≤ 2.11) and fails every shot with all lights ×0.9 (p99 ≥ 2.60);
the margin is thin, so on another GPU check an unchanged render first.
Approved stills must be RGB over the page (as `studio-stills` writes them),
not transparent:

```bash
cargo run --release -p vcad-viewer-wasm --features stills --bin studio-stills -- \
  <scene dir> /tmp/look --tool knub --shots hero,side,detail \
  --samples 64 --width 600 --denoise off --check <approved dir>
```

It needs a GPU, so CI does not run it (hosted runners have none); run it
before merging a change to the tracer, the rig or the tone.

## Demo

```bash
node packages/viewer/scripts/build.mjs
VCAD_REPO=$PWD uv run ... python ../rose/arm/viewer/bake_lymb.py packages/viewer/scenes/lymb
node packages/viewer/scripts/serve.mjs       # http://localhost:4178/demo/
```

`demo/pick.html` is the gryp pick and place, driven only through the
`createViewer` object: open, close on the Ø82 mug, lift it level, swing it on
J1, set it down, let go. It logs how far the mug moved at the grab and the
release (both 0) and its worst tilt in the carry. Flags: `?at=x,y` (the mug,
mm), `?z=` (grip height), `?swing=` (J1 degrees), `?prop=` (another of the scene's props).

Demo flags: `?play` runs the motion loop, `?nograb` turns grabbing off,
`?sdr` keeps an 8-bit canvas on an HDR display,
`?sweep` swings three joints forever (to judge a moving picture).

`scenes/` is not checked in. WebGPU needs a secure context: `localhost` is
one, a LAN address is not, so a phone needs HTTPS in front of the server.
