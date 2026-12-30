# Windows D3D11 ↔ Vulkan probe

Windows x64, Visual Studio 2022 Build Tools (MSVC 14.44), Windows SDK
10.0.26100.0 and the GPU driver's Vulkan 1.2 loader. No Vulkan SDK is needed.
Run from this directory in cmd.exe with other GPU tests stopped.

```bat
call build.cmd && probe.exe > result.json
```

Exit 0 requires both sync paths and both formats to pass. Exit 1 means a trial
failed. Exit 2 means setup or a submitted queue failed, so discard partial JSON.
The default D3D11 hardware adapter must match all eight Vulkan LUID bytes.

For each frame, D3D11 uploads a changing pattern into alternating array slices
and copies one slice into an NT texture. Vulkan imports two dedicated images,
creates Y and UV views, swaps the two horizontal halves of both planes with
`vkCmdCopyImage`, then hands the output to D3D11. Only this diagnostic stages
the output to compare every byte, including the low six zero bits of P010.
The test uses synthetic 256 × 128 textures. It measures neither RIFE inference
nor playback throughput.

- `sampled` and `storage` query each usage separately with flags zero.
  The combined query uses mutable format and extended usage as in RIFE.
  Successful view creation and transfer do not exercise a storage shader.
- Fence trials use a bounded host wait, queue timeline waits and signals,
  and a separate final queue signal as used when RIFE completes a call.
  Both D3D11 signals and keyed releases are followed by `Flush()`.
- After 512 warm-up frames the tool times 1,000 reuse cycles per trial.
  Handle counts cover the entire process. The initial count includes driver
  initialization effects and is reported separately. A positive measured
  delta fails the trial. The counts do not measure VRAM or driver allocations.
- `rx7800xt-probe-report.json` was captured on Windows driver 32.0.32031.5009.
  In an additional trial on this driver, a host `vkSignalSemaphore` following
  a queue signal did not reach the D3D11 event within 2 seconds for either
  format. The recorded path uses queue signals throughout.
