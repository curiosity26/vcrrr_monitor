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
#include <linux/slab.h>

#include <drm/drm_drv.h>
#include <drm/drm_modes.h>
#include <drm/drm_gem_atomic_helper.h>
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
#include <drm/drm_probe_helper.h>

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
		.flags = DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NHSYNC,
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
		.flags = DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NHSYNC,
	},
};

#define VCMIRROR_NUM_MODES  ARRAY_SIZE(vcrrr_modes)

/* ---------------------------------------------------------------------------
 * Framebuffer helpers
 * --------------------------------------------------------------------------- */

static const struct drm_framebuffer_funcs vcrrr_fb_funcs = {
	.destroy = drm_gem_fb_destroy,
};

static struct drm_framebuffer *vcrrr_fb_create(struct drm_device *dev,
			   struct drm_file *file_priv,
			   const struct drm_format_info *info,
			   const struct drm_mode_fb_cmd2 *mode_cmd)
{
	return drm_gem_fb_create_with_funcs(dev, file_priv, info, mode_cmd,
					   &vcrrr_fb_funcs);
}

/* ---------------------------------------------------------------------------
 * Mode config
 * --------------------------------------------------------------------------- */

static const struct drm_mode_config_funcs vcrrr_mode_config_funcs = {
	.fb_create = vcrrr_fb_create,
	.atomic_check = drm_atomic_helper_check,
	.atomic_commit = drm_atomic_helper_commit,
};

/* ---------------------------------------------------------------------------
 * Plane helpers
 * --------------------------------------------------------------------------- */

static const struct drm_plane_helper_funcs vcrrr_plane_helper_funcs = {
	.prepare_fb = drm_gem_plane_helper_prepare_fb,
};

static const struct drm_plane_funcs vcrrr_plane_funcs = {
	.update_plane = drm_atomic_helper_update_plane,
	.disable_plane = drm_atomic_helper_disable_plane,
	.destroy = drm_plane_cleanup,
	.reset = drm_atomic_helper_plane_reset,
};

/* ---------------------------------------------------------------------------
 * Connector helpers
 * --------------------------------------------------------------------------- */

static int vcrrr_connector_get_modes(struct drm_connector *connector)
{
	int i;

	for (i = 0; i < VCMIRROR_NUM_MODES; i++)
		drm_mode_probed_add(connector, (struct drm_display_mode *)&vcrrr_modes[i]);

	return VCMIRROR_NUM_MODES;
}

static const struct drm_connector_helper_funcs vcrrr_connector_helper_funcs = {
	.get_modes = vcrrr_connector_get_modes,
};

static const struct drm_connector_funcs vcrrr_connector_funcs = {
	.fill_modes = drm_helper_probe_single_connector_modes,
	.reset = drm_atomic_helper_connector_reset,
	.destroy = drm_connector_cleanup,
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

static const struct drm_crtc_helper_funcs vcrrr_crtc_helper_funcs = {
	/* Empty — atomic helpers handle everything */
};

static const struct drm_crtc_funcs vcrrr_crtc_funcs = {
	.reset = drm_atomic_helper_crtc_reset,
	.destroy = drm_crtc_cleanup,
	.set_config = drm_atomic_helper_set_config,
	.page_flip = drm_atomic_helper_page_flip,
};

/* ---------------------------------------------------------------------------
 * DRM driver definition
 * --------------------------------------------------------------------------- */

static const struct drm_driver vcrrr_drm_driver = {
	.driver_features = DRIVER_MODESET | DRIVER_GEM | DRIVER_ATOMIC,

	.name = DRIVER_NAME,
	.desc = DRIVER_DESC,
	.major = 0,
	.minor = 1,
	.patchlevel = 0,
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

	/* Allocate our device wrapper */
	vcrrr = devm_kzalloc(&pdev->dev, sizeof(*vcrrr), GFP_KERNEL);
	if (!vcrrr)
		return -ENOMEM;

	vcrrr->current_width = VCMIRROR_DEFAULT_WIDTH;
	vcrrr->current_height = VCMIRROR_DEFAULT_HEIGHT;
	vcrrr->pixel_format = DRM_FORMAT_XRGB8888;
	vcrrr->capture_period = ns_to_ktime(NSEC_PER_SEC / VCMIRROR_FPS);
	mutex_init(&vcrrr->lock);

	/* Allocate DRM device — returns a pointer to the drm_device */
	drm = drm_dev_alloc(&vcrrr_drm_driver, &pdev->dev);
	if (IS_ERR(drm)) {
		ret = PTR_ERR(drm);
		pr_err(DRIVER_NAME ": drm_dev_alloc failed: %d\n", ret);
		return ret;
	}

	/* Store pointers for later use */
	vcrrr->drm_ptr = drm;
	drm->dev_private = vcrrr;
	vcrrr_dev = vcrrr;

	/* Initialize mode config */
	drm->mode_config.funcs = &vcrrr_mode_config_funcs;

	/* Register DRM device */
	ret = drm_dev_register(drm, 0);
	if (ret) {
		pr_err(DRIVER_NAME ": drm_dev_register failed: %d\n", ret);
		drm_dev_put(drm);
		return ret;
	}

	platform_set_drvdata(pdev, vcrrr);
	pr_info(DRIVER_NAME ": probe complete\n");
	return 0;
}

static void vcrrr_remove(struct platform_device *pdev)
{
	struct vcrrr_device *vcrrr = platform_get_drvdata(pdev);

	if (vcrrr && vcrrr->drm_ptr) {
		drm_dev_unregister(vcrrr->drm_ptr);
		drm_dev_put(vcrrr->drm_ptr);
	}

	platform_set_drvdata(pdev, NULL);
	vcrrr_dev = NULL;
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