# Dice Bag

A dock section and a Now tile that remember the last roll, plus launcher
results under the `roll` keyword.

## Try it

1. Build the package and copy `dist\dice@lab` into the Wisp plugins folder.
2. Turn **Dice Bag** on in Settings › Plugins.
3. Click the `d6` button to roll 2d6, or `$` to flip a coin. Scroll over the
   dice button for a d6.
4. In the launcher, type `roll 2d6`, `roll d20`, `roll 3d8` or `roll coin`.
   Pick a result to roll it.
5. Set a key for **Roll 2d6** in Settings to roll from anywhere.
6. Open Now and click the **Last roll** tile.

The card art shows the rolled face. The hover card and badge keep the counts.

## Build

From the repository root on Windows:

```powershell
.\plugins\dice\build.ps1
```

The package lands in `dist\dice@lab`.
