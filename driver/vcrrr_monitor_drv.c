/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * vcrrr_monitor — Virtual monitor DRM driver.
 *
 * Registers a virtual 4K@30fps display with the DRM subsystem and provides
 * a character device for userspace to read captured framebuffer data.
 */

#include <linux/module.h>
#include <linux/kernel.h>
#include <linux/init.h>
#include <linux/platform_device.h>
#include <linux/dma-buf.h>

#include <drm/drm_drv.h>
#include <drm/drm_device.h>
#include <drm/drm_file.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_connector.h>
#include <drm/drm_encoder.h>
#include <drm/drm_crtc.h>
#include <drm/drm_plane.h>
#include <drm/drm_gem.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_modeset_helper_vtables.h>
#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_fb_helper.h>

#include "vcrrr_internal.h"
#include "vcrrr_ioctl.h"

#define DRIVER_NAME  "vcrrr_monitor"
#define DRIVER_DESC  "Virtual 4K Monitor with Frame Capture"

/* Global device pointer — used by capture subsystem */
struct vcrrr_device *vcrrr_dev;

/* ---------------------------------------------------------------------------
 * Display modes
 * --------------------------------------------------------------------------- */

static const struct drm_display_mode vcrrr_modes[] = {
	{
		.name = "3840x2160",
		.type = DRM_MODE_TYPE_DRIVER | DRM_MODE_TYPE_PREFERRED,
		.clock = 297000,  /* kHz — reduced-clock for 30Hz */
		.hdisplay = 3840,
		.hsync_start = 3888,
		.hsync_end = 3920,
		.htotal = 4000,
		.vdisplay = 2160,
		.vsync_start = 2163,
		.vsync_end = 2168,
		.vtotal = 2222,
		.flags = DRM_MODE_FLAG_PIC_HSYNC | DRM_MODE_FLAG_NHSYNC,
	},
	{
		.name = "1920x1080",
		.type = DRM_MODE_TYPE_DRIVER,
		.clock = 74250,   /* kHz — 1080p@30 */
		.hdisplay = 1920,
		.hsync_start = 1968,
		.hsync_end = 2000,
		.htotal = 2080,
		.vdisplay = 1080,
		.vsync_start = 1083,
		.vsync_end = 1088,
		.vtotal = 1123,
		.flags = DRM_MODE_FLAG_PIC_HSYNC | DRM_MODE_FLAG_NHSYNC,
	},
};

#define VCMIRROR_NUM_MODES  ARRAY_SIZE(vcrrr_modes)

/* ---------------------------------------------------------------------------
 * Plane helpers
 * --------------------------------------------------------------------------- */

static const struct drm_plane_funcs vcrrr_plane_funcs = {
	.update_plane = drm_atomic_helper_update_plane,
	.disable_plane = drm_atomic_helper_disable_plane,
	.destroy = drm_universal_plane_init,
	.reset = drm_atomic_helper_plane_reset,
};

static const struct drm_plane_helper_funcs vcrrr_plane_helper_funcs = {
	.atomic_check = drm_atomic_helper_check_plane_state,
};

/* ---------------------------------------------------------------------------
 * Framebuffer creation (shmem-backed GEM)
 * --------------------------------------------------------------------------- */

static int vcrrr_fb_create(struct drm_device *dev,
			   struct drm_file *file_priv,
			   const struct drm_mode_fb_cmd2 *mode_cmd)
{
	struct drm_gem_object *obj;
	struct drm_framebuffer *fb;

	obj = drm_gem_shmem_create(dev, mode_cmd->width * mode_cmd->height * 4);
	if (IS_ERR(obj))
		return PTR_ERR(obj);

	fb = drm_gem_fb_create_with_funcs(dev, file_priv, mode_cmd,
					  &vcrrr_plane_helper_funcs);
	if (IS_ERR(fb)) {
		drm_gem_object_put(obj);
		return PTR_ERR(fb);
	}

	fb->obj[0] = obj;
	return 0;
}

/* ---------------------------------------------------------------------------
 * Mode config
 * --------------------------------------------------------------------------- */

static int vcrrr_atomic_check(struct drm_device *dev,
			      struct drm_atomic_state *state)
{
	return drm_atomic_helper_check(dev, state);
}

static const struct drm_mode_config_funcs vcrrr_mode_config_funcs = {
	.fb_create = vcrrr_fb_create,
	.atomic_check = vcrrr_atomic_check,
	.atomic_commit = drm_atomic_helper_commit,
};

/* ---------------------------------------------------------------------------
 * Connector helpers
 * --------------------------------------------------------------------------- */

static int vcrrr_connector_get_modes(struct drm_connector *connector)
{
	int i;

	for (i = 0; i < VCMIRROR_NUM_MODES; i++)
		drm_mode_probed_add(connector, (drm_display_mode *)&vcrrr_modes[i]);

	return VCMIRROR_NUM_MODES;
}

static const struct drm_connector_funcs vcrrr_connector_funcs = {
	.fill_modes = drm_helper_probe_single_connector_modes,
	.reset = drm_atomic_helper_connector_reset,
	.destroy = drm_connector_cleanup,
};

static const struct drm_connector_helper_funcs vcrrr_connector_helper_funcs = {
	.get_modes = vcrrr_connector_get_modes,
};

/* ---------------------------------------------------------------------------
 * Encoder helpers
 * --------------------------------------------------------------------------- */

static const struct drm_encoder_funcs vcrrr_encoder_funcs = {
	.destroy = drm_encoder_cleanup,
};

/* ---------------------------------------------------------------------------
 * CRTC helpers
 * --------------------------------------------------------------------------- */

static const struct drm_crtc_funcs vcrrr_crtc_funcs = {
	.reset = drm_atomic_helper_crtc_reset,
	.destroy = drm_crtc_cleanup,
	.set_config = drm_atomic_helper_set_config,
	.page_flip = drm_atomic_helper_page_flip,
};

static const struct drm_crtc_helper_funcs vcrrr_crtc_helper_funcs = {
	.atomic_check = drm_atomic_helper_check_crtc_state,
};

/* ---------------------------------------------------------------------------
 * DRM driver definition
 * --------------------------------------------------------------------------- */

static const struct drm_driver vcrrr_drm_driver = {
	.driver_features = DRIVER_MODE_SET | DRIVER_GEM | DRIVER_ATOMIC,
	.gem_create_object = drm_gem_shmem_create,
	.dumb_create = drm_gem_shmem_dumb_create,

	.ioctls = NULL,  /* use default DRM ioctls */
	.fops = NULL,    /* set below after char device is registered */

	.name = DRIVER_NAME,
	.desc = DRIVER_DESC,
	.date = "20251205",
	.major = 0,
	.minor = 1,
};

/* ---------------------------------------------------------------------------
 * Platform driver
 * --------------------------------------------------------------------------- */

static int vcrrr_probe(struct platform_device *pdev)
{
	struct vcrrr_device *vcrrr;
	struct drm_device *drm;
	int ret;

	pr_info(DRIVER_NAME ": probing\n");

	vcrrr = kzalloc(sizeof(*vcrrr), GFP_KERNEL);
	if (!vcrrr)
		return -ENOMEM;

	vcrrr->current_width = VCMIRROR_DEFAULT_WIDTH;
	vcrrr->current_height = VCMIRROR_DEFAULT_HEIGHT;
	vcrrr->pixel_format = DRM_FORMAT_XRGB8888;
	vcrrr->capture_period = ns_to_ktime(NSEC_PER_SEC / VCMIRROR_FPS);
	mutex_init(&vcrrr->lock);

	/* Allocate DRM device */
	drm = &vcrrr->drm;
	ret = drm_dev_alloc(&vcrrr_drm_driver, &pdev->dev);
	if (ret) {
		pr_err(DRIVER_NAME ": drm_dev_alloc failed: %d\n", ret);
		kfree(vcrrr);
		return ret;
	}

	drm->dev_private = vcrrr;
	vcrrr_dev = vcrrr;

	/* Initialize mode config */
	drm->mode_config.funcs = &vcrrr_mode_config_funcs;

	/* Register DRM device */
	ret = drm_dev_register(drm, 0);
	if (ret) {
		pr_err(DRIVER_NAME ": drm_dev_register failed: %d\n", ret);
		drm_dev_put(drm);
		kfree(vcrrr);
		return ret;
	}

	platform_set_drvdata(pdev, vcrrr);
	pr_info(DRIVER_NAME ": probe complete\n");
	return 0;
}

static int vcrrr_remove(struct platform_device *pdev)
{
	struct vcrrr_device *vcrrr = platform_get_drvdata(pdev);

	drm_dev_unregister(&vcrrr->drm);
	drm_dev_put(&vcrrr->drm);
	platform_set_drvdata(pdev, NULL);
	vcrrr_dev = NULL;
	kfree(vcrrr);
	return 0;
}

static const struct of_device_id vcrrr_of_match[] = {
	{ .compatible = "vcrrr,monitor" },
	{ }
};

static const struct platform_device_id vcrrr_id_table[] = {
	{ "vcrrr_monitor", 0 },
	{ }
};

MODULE_DEVICE_TABLE(of, vcrrr_of_match);
MODULE_DEVICE_TABLE(platform, vcrrr_id_table);

static struct platform_driver vcrrr_platform_driver = {
	.probe = vcrrr_probe,
	.remove = vcrrr_remove,
	.id_table = vcrrr_id_table,
	.driver = {
		.name = DRIVER_NAME,
		.of_match_table = vcrrr_of_match,
	},
};

module_platform_driver(vcrrr_platform_driver);

MODULE_AUTHOR("Alex Boyce");
MODULE_DESCRIPTION(DRIVER_DESC);
MODULE_LICENSE("GPL");
MODULE_VERSION("0.1.0");