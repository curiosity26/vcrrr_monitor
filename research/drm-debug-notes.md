# Research Notes — DRM Virtual Display Drivers

## Resolved (2026-12-08): the "hang" was a leftover from an earlier oops

The probe never hung. On Dec 6 18:07 the first insmod of a build without
`drmm_mode_config_init()` oopsed (journal: `journalctl -k`):

    Unable to handle kernel NULL pointer dereference at virtual address 0000000000000044
    pc : drm_mode_config_validate+0x90/0x560
     drm_dev_register+0x23c/0x320
     vcrrr_probe+0xc8/0x138 [vcrrr_monitor]

(x21 = 0xfffffffffffffff8: a list entry computed from a NULL `next`, i.e. the
mode_config object lists were never initialized.)

The oops killed that insmod but left the module in `coming` state
(`/sys/module/vcrrr_monitor/initstate`). Every later insmod of a module with
the same name blocks in `module_patient_check_exists` waiting for it, forever,
without running any of its own code. That's why no new debug prints appeared,
and none of the hypotheses below (vblank, mode dimensions, drmm deadlock)
applied. A module stuck in `coming` can't be unloaded: reboot the VM.

How to spot it next time:
- `cat /sys/module/vcrrr_monitor/initstate` says `coming` with no task in
  `do_init_module` (`grep -l do_init_module /proc/*/task/*/stack`)
- `cat /proc/<insmod pid>/stack` shows `module_patient_check_exists`
- `journalctl -k | grep -E "Oops|Unable to handle"` (dmesg -C doesn't clear the journal)

## (Superseded) Problem: Module hangs on insmod after adding display objects

### Symptom
- `insmod vcrrr_monitor.ko` never returns (hangs indefinitely)
- No new dmesg output after "vcrrr_monitor: probing"
- Previous oops (before drmm_mode_config_init fix) was at `drm_mode_config_validate`
- After adding connector/encoder/CRTC/plane init, module compiles but hangs

### Hypothesis
The hang is likely in `drm_dev_register()` or one of the `drmm_*_init` calls. Possible causes:

1. **Missing `drm_vblank_init()`** — Many drivers call this before register. Without it, vblank infrastructure may not be set up and something blocks waiting for it.

2. **Missing mode_config min/max dimensions** — `drm_mode_config_validate` may need `min_width`, `min_height`, `max_width`, `max_height` set. If they're 0, validation might loop or block.

3. **Deadlock in drmm_ cleanup registration** — The `drmm_connector_init` / `drmm_encoder_init` / `drmm_crtc_init_with_planes` functions register cleanup actions via device-managed resources. If the DRM device isn't fully initialized, these might deadlock on a mutex.

4. **Connector status not propagated** — We set `connector_status_connected` but maybe the mode probe (`fill_modes`) isn't being triggered correctly, causing a wait.

### Reference: What other virtual/simple drivers do

Looking at kernel source for similar drivers (cirrus-qemu, simple-kms, virtual):
- They typically call `drm_vblank_init()` after creating CRTCs
- They set `mode_config.min_width/min_height/max_width/max_height`
- They use `drmm_` prefixed variants for auto-cleanup
- Some call `drm_mode_config_reset()` after init

### Next Debugging Steps
1. Add `pr_info` between every major step in probe() to identify exactly where it hangs
2. Add `drm_vblank_init(drm, 1)` after CRTC creation
3. Set mode_config dimensions: min=64x64, max=7680x4320
4. Try `drm_mode_config_reset(drm)` before register

### Key API Signatures (kernel 7.0.0-43)

```c
int drm_vblank_init(struct drm_device *dev, unsigned int num_crtcs);

int drmm_connector_init(struct drm_device *dev,
                        struct drm_connector *connector,
                        const struct drm_connector_funcs *funcs,
                        int connector_type,
                        struct i2c_adapter *ddc);

int drmm_encoder_init(struct drm_device *dev,
                      struct drm_encoder *encoder,
                      const struct drm_encoder_funcs *funcs,
                      int encoder_type, const char *name, ...);

int drmm_crtc_init_with_planes(struct drm_device *dev,
                               struct drm_crtc *crtc,
                               struct drm_plane *primary,
                               struct drm_plane *cursor,
                               const struct drm_crtc_funcs *funcs,
                               const char *name, ...);

int drm_universal_plane_init(struct drm_device *dev,
                             struct drm_plane *plane,
                             uint32_t possible_crtcs,
                             const struct drm_plane_funcs *funcs,
                             const uint32_t *formats,
                             unsigned int format_count,
                             const uint64_t *format_modifiers,
                             enum drm_plane_type type,
                             const char *name, ...);

void drm_connector_attach_encoder(struct drm_connector *connector,
                                   struct drm_encoder *encoder);
```

### Mode Config Fields
```c
struct drm_mode_config {
    unsigned int min_width, min_height;
    unsigned int max_width, max_height;
    const struct drm_mode_config_funcs *funcs;
    // ...
};
```

### Build Environment
- Kernel: 7.0.0-43-generic (aarch64)
- GCC: 15.2.0
- Headers: /usr/src/linux-headers-7.0.0-43-generic/
- Module compiles with zero errors/warnings (except compiler mismatch warning)