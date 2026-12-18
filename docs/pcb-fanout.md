# BGA fanout (`vcad fanout`, `vcad route --fanout`)

Via-in-pad fanout for HDI boards, done in the router
(`vcad_ecad_pcb::router::fanout`) instead of a per-board script. It is a port
of rose's `fanout.py` (brain, kore) and reproduces its output line for line on
both boards.

```bash
# route with the fanout applied first (in memory; the .loon is untouched)
vcad route --microvia 0.25,0.10 --escape F.Cu,In2.Cu,In5.Cu,In8.Cu,B.Cu \
  --fanout fanout.json board.loon board.kicad_pcb

# summary only, or the copper as a loon block (EcadViaSpan / EcadTrace / EcadPourRect)
vcad fanout board.loon fanout.json
vcad fanout board.loon fanout.json --loon > fanout.block
```

## What it lays

1. **Ball vias.** One microvia in every used ball of each listed BGA, from the
   part's own side. GND balls drop to `gnd_layer`. Plane-rail balls drop to their
   rail's region layer. Signal balls drop to `signal_layer`; if it is `null`,
   they are left to `route --escape`.
2. **Ball-field webbing.** At 0.4 to 0.65 mm pitch the plane leaves no copper
   between foreign ball vias, so it breaks into islands under the field. Each
   net's ball vias are joined on its plane layer by a Kruskal spanning tree of
   links (`web_width`, up to `web_max` long). Each link stays `web_clear` from
   every foreign ball via and from every board via through that layer.
3. **Rail regions.** Every plane rail and board rail with two or more pads gets
   a region on its layer. The region is a nearest-pad (Voronoi) partition on a
   `region_step` grid, clipped to the rail's pad box plus `region_margin`. Stray
   patches are joined to the rail's biggest patch by a 0-1 BFS corridor, which
   prefers empty cells over foreign ones. The result is emitted as rectangle
   pours: row runs merged down, with `region_overhang` per side. The smaller rail
   gets the higher priority.

Rerunning on a board that already has the vias doesn't lay them twice. Balls
with a same-net via are counted as `existing` and skipped, with a warning.

## Spec

```json
{
  "components": ["U_SOC", "U_DRAM0", "U_DRAM1"],
  "via": [0.25, 0.10],
  "gnd_net": "GND",
  "gnd_layer": "In1.Cu",
  "signal_layer": null,
  "plane_rails": ["VDD_CPU_BIG0_S0", "VDD_CPU_BIG1_S0", "VDD_CPU_LIT_S0", "VDD_GPU_S0",
                  "VDD_NPU_S0", "VDD_VDENC_S0", "VDD_LOGIC_S0", "VDD_DDR_S0",
                  "VDD2_DDR_S3", "VDDQ_DDR_S0"],
  "power_layer": "In3.Cu",
  "rail_layers": {"VDD2_DDR_S3": "In6.Cu", "VDDQ_DDR_S0": "In3.Cu"},
  "board_rails": ["VCC_SYSIN", "VDD_IN"],
  "board_rail_layer": "In6.Cu"
}
```

`plane_rails` entries match exactly, or by prefix with a trailing `*`.

Tunables, with their defaults: `web_width` 0.1, `web_max` 1.05, `web_clear`
0.27, `region_step` 0.4, `region_overhang` 0.05, `region_margin` 0.8.

`no_web` and `no_regions` switch off stages 2 and 3.

## Known limits (follow-ups)

- **Same-net ball links.** A web link counts only ball vias as foreign, not
  signal balls that have no via yet (escape mode). The escape then routes
  around the links.
- **Corridor overwrites.** A corridor can overwrite a foreign cell that was
  the last link between that rail's own patches. `fanout.py` has the same
  behaviour, and the per-layer `still_split` report shows the result.
- **Spec lives outside the `.loon`.** A loon form would need an IR field and
  `ir:gen`.
