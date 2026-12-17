# Own models (experimental)

Put a shape of your own in place of one of the game's stock shapes, in your own game. Every copy
of that stock model then shows your shape. It's off by default, uses files on your own PC only,
and a server can't send it yet.

Tested in the game: six kiosks along the shore showed a diamond instead, from the first load on.

## What it can and can't do

- **Can:** change the position and the normal of every corner, and which corners make each
  triangle. A shape may be smaller than the stock one, never larger: at most as many corners
  and triangles, and inside the stock part's box.
- **Keeps:** the stock colours and materials, and its collision. The stock shape's collision
  stays, so your shape can't be walked through differently.
- **Can't yet:** larger shapes, new models (a new name), pictures, and getting files from a
  server.

## Steps

All commands go in the F9 console, in free roam.

1. **Find the stock part.** Run `models watch 60`, then go where the model loads for the first
   time. After a minute the game writes `watch-<time>.txt` in
   `%LOCALAPPDATA%\larp\mods-data\sixm\models`. Each line is one block the game loaded: time,
   length, corner count, layout, SHA-256, and for corner blocks `box low high`. A model's
   triangle block is the line after its corner block. The box is in the model's own space: a
   street kiosk is `-0.418,-0.418,0.000 0.418,0.418,2.234`.
   Once map files are in, `mod sixm parts` lists the models near you by key.
2. **List it.** Write `targets.json` in the same folder: one entry per detail level.
   ```json
   [{"part": 0, "lod": 0, "low": [-0.418, -0.418, 0.0], "high": [0.418, 0.418, 2.234],
     "points": [2400, "<corner block SHA-256>"], "triangles": [672, "<triangle block SHA-256>"]}]
   ```
3. **Make the shape.** Files are `*.s6mo` in the same folder. There is no maker tool yet. For
   now `OWN_MODELS_DIR=<folder> cargo test -p sixm --lib own_models::maker -- --ignored`
   writes `diamond.s6mo`, a diamond that fills each listed box.
4. **Switch on.** Run `models on`. Every load of the listed stock blocks from then on shows your
   shape, the first one included: no second watch needed. `models` shows the counts: both halves
   `offered` once per load, `replaced` up, `refused` 0. Turn it off with `models off`. That only
   stops later loads: what's already loaded stays until it unloads.

A model that is still loaded when you switch on keeps its stock shape. Your shape shows the next
time the game loads it.
