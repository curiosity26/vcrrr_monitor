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
#include <drm/drm_managed.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_modeset_helper_vtables.h>
#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_vblank.h>
#include <drm/drm_mode_config.h>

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
	/* No .destroy: drmm_* init/alloc registers the cleanup. */
	.reset = drm_atomic_helper_plane_reset,
	.atomic_duplicate_state = drm_atomic_helper_plane_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_plane_destroy_state,
};

/* ---------------------------------------------------------------------------
 * Connector helpers
 * --------------------------------------------------------------------------- */

static int vcrrr_connector_get_modes(struct drm_connector *connector)
{
	int i, count = 0;

	/*
	 * drm_mode_probed_add() links the mode into the connector's list and
	 * the core frees it later, so it needs a heap copy per probe. The
	 * table itself is const (read-only memory).
	 */
	for (i = 0; i < VCMIRROR_NUM_MODES; i++) {
		struct drm_display_mode *mode;

		mode = drm_mode_duplicate(connector->dev, &vcrrr_modes[i]);
		if (!mode)
			break;
		drm_mode_probed_add(connector, mode);
		count++;
	}

	return count;
}

static const struct drm_connector_helper_funcs vcrrr_connector_helper_funcs = {
	.get_modes = vcrrr_connector_get_modes,
};

static const struct drm_connector_funcs vcrrr_connector_funcs = {
	.fill_modes = drm_helper_probe_single_connector_modes,
	.reset = drm_atomic_helper_connector_reset,
	.atomic_duplicate_state = drm_atomic_helper_connector_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_connector_destroy_state,
	/* No .destroy: drmm_* init/alloc registers the cleanup. */
};

/* ---------------------------------------------------------------------------
 * Encoder helpers
 * --------------------------------------------------------------------------- */

static const struct drm_encoder_funcs vcrrr_encoder_funcs = {
	/* No .destroy: drmm_* init/alloc registers the cleanup. */
};

/* ---------------------------------------------------------------------------
 * CRTC helpers
 * --------------------------------------------------------------------------- */

static const struct drm_crtc_helper_funcs vcrrr_crtc_helper_funcs = {
	/* Empty — atomic helpers handle everything */
};

static const struct drm_crtc_funcs vcrrr_crtc_funcs = {
	.reset = drm_atomic_helper_crtc_reset,
	.atomic_duplicate_state = drm_atomic_helper_crtc_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_crtc_destroy_state,
	/* No .destroy: drmm_* init/alloc registers the cleanup. */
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
 * Display object initialization helpers
 * --------------------------------------------------------------------------- */

static const uint32_t vcrrr_plane_formats[] = {
	DRM_FORMAT_XRGB8888,
};

/*
 * All display objects are DRM-managed: their memory and their cleanup are
 * released by drm_dev_put() when the last reference goes away, in reverse
 * order of registration (cleanup first, then the memory). Nothing here is
 * freed by hand.
 */

/* Returns the plane or an ERR_PTR. */
static struct drm_plane *vcrrr_plane_init(struct drm_device *drm)
{
	struct vcrrr_plane *vp;

	/* possible_crtcs is set once the CRTC exists (see vcrrr_probe). */
	vp = drmm_universal_plane_alloc(drm, struct vcrrr_plane, plane, 0,
					&vcrrr_plane_funcs,
					vcrrr_plane_formats,
					ARRAY_SIZE(vcrrr_plane_formats),
					NULL, /* linear modifier only */
					DRM_PLANE_TYPE_PRIMARY, "vcrrr-plane");
	if (IS_ERR(vp))
		return ERR_CAST(vp);

	drm_plane_helper_add(&vp->plane, &vcrrr_plane_helper_funcs);
	return &vp->plane;
}

/* Returns the CRTC or an ERR_PTR. */
static struct drm_crtc *vcrrr_crtc_init(struct drm_device *drm,
					struct drm_plane *primary)
{
	struct vcrrr_crtc *vc;

	vc = drmm_crtc_alloc_with_planes(drm, struct vcrrr_crtc, crtc,
					 primary, NULL, &vcrrr_crtc_funcs,
					 "vcrrr-crtc");
	if (IS_ERR(vc))
		return ERR_CAST(vc);

	drm_crtc_helper_add(&vc->crtc, &vcrrr_crtc_helper_funcs);
	return &vc->crtc;
}

static int vcrrr_encoder_init(struct drm_device *drm,
			      struct drm_encoder **out)
{
	struct drm_encoder *enc;
	int ret;

	enc = drmm_kzalloc(drm, sizeof(*enc), GFP_KERNEL);
	if (!enc)
		return -ENOMEM;

	ret = drmm_encoder_init(drm, enc, &vcrrr_encoder_funcs,
				DRM_MODE_ENCODER_VIRTUAL, "vcrrr-enc");
	if (ret)
		return ret;

	*out = enc;
	return 0;
}

static int vcrrr_connector_init(struct drm_device *drm,
				struct vcrrr_connector **out)
{
	struct vcrrr_connector *conn;
	int ret;

	conn = drmm_kzalloc(drm, sizeof(*conn), GFP_KERNEL);
	if (!conn)
		return -ENOMEM;

	ret = drmm_connector_init(drm, &conn->connector,
				  &vcrrr_connector_funcs,
				  DRM_MODE_CONNECTOR_VIRTUAL, NULL);
	if (ret)
		return ret;

	drm_connector_helper_add(&conn->connector,
				 &vcrrr_connector_helper_funcs);

	conn->connector.status = connector_status_connected;
	*out = conn;
	return 0;
}

/* ---------------------------------------------------------------------------
 * Platform driver
 * --------------------------------------------------------------------------- */

static int vcrrr_probe(struct platform_device *pdev)
{
	struct vcrrr_device *vcrrr;
	struct drm_device *drm;
	struct vcrrr_connector *conn;
	struct drm_encoder *enc;
	struct drm_crtc *crtc;
	struct drm_plane *plane;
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

	/* Initialize mode config (must call init before setting funcs) */
	pr_info(DRIVER_NAME ": step 1 - drmm_mode_config_init\n");
	ret = drmm_mode_config_init(drm);
	if (ret) {
		pr_err(DRIVER_NAME ": drmm_mode_config_init failed: %d\n", ret);
		goto err_cleanup;
	}
	drm->mode_config.funcs = &vcrrr_mode_config_funcs;

	/* Set mode config dimensions */
	drm->mode_config.min_width = 64;
	drm->mode_config.min_height = 64;
	drm->mode_config.max_width = 7680;
	drm->mode_config.max_height = 4320;

	/* Primary plane first: the CRTC takes it at init time. */
	pr_info(DRIVER_NAME ": step 2 - plane init\n");
	plane = vcrrr_plane_init(drm);
	if (IS_ERR(plane)) {
		ret = PTR_ERR(plane);
		pr_err(DRIVER_NAME ": plane init failed: %d\n", ret);
		goto err_cleanup;
	}

	pr_info(DRIVER_NAME ": step 3 - crtc init\n");
	crtc = vcrrr_crtc_init(drm, plane);
	if (IS_ERR(crtc)) {
		ret = PTR_ERR(crtc);
		pr_err(DRIVER_NAME ": crtc init failed: %d\n", ret);
		goto err_cleanup;
	}
	plane->possible_crtcs = drm_crtc_mask(crtc);

	pr_info(DRIVER_NAME ": step 4 - encoder init\n");
	ret = vcrrr_encoder_init(drm, &enc);
	if (ret) {
		pr_err(DRIVER_NAME ": encoder init failed: %d\n", ret);
		goto err_cleanup;
	}
	enc->possible_crtcs = drm_crtc_mask(crtc);

	pr_info(DRIVER_NAME ": step 5 - connector init\n");
	ret = vcrrr_connector_init(drm, &conn);
	if (ret) {
		pr_err(DRIVER_NAME ": connector init failed: %d\n", ret);
		goto err_cleanup;
	}

	pr_info(DRIVER_NAME ": step 6 - attach encoder\n");
	ret = drm_connector_attach_encoder(&conn->connector, enc);
	if (ret) {
		pr_err(DRIVER_NAME ": attach encoder failed: %d\n", ret);
		goto err_cleanup;
	}

	pr_info(DRIVER_NAME ": step 7 - vblank init\n");
	ret = drm_vblank_init(drm, 1);
	if (ret) {
		pr_err(DRIVER_NAME ": vblank init failed: %d\n", ret);
		goto err_cleanup;
	}

	/* Create initial atomic state via the .reset hooks. */
	drm_mode_config_reset(drm);

	/* Register DRM device */
	pr_info(DRIVER_NAME ": step 8 - drm_dev_register\n");
	ret = drm_dev_register(drm, 0);
	if (ret) {
		pr_err(DRIVER_NAME ": drm_dev_register failed: %d\n", ret);
		goto err_cleanup;
	}

	pr_info(DRIVER_NAME ": step 9 - registered successfully\n");

	platform_set_drvdata(pdev, vcrrr);
	pr_info(DRIVER_NAME ": probe complete\n");
	return 0;

err_cleanup:
	/* drmm_mode_config_init() registered a managed cleanup; the final
	 * drm_dev_put() runs it. Calling drm_mode_config_cleanup() here would
	 * clean up twice. vcrrr itself is devm memory, freed when probe fails,
	 * so drop the global pointer to it. */
	vcrrr_dev = NULL;
	drm_dev_put(drm);
	return ret;
}

static void vcrrr_remove(struct platform_device *pdev)
{
	struct vcrrr_device *vcrrr = platform_get_drvdata(pdev);

	if (vcrrr && vcrrr->drm_ptr) {
		drm_dev_unregister(vcrrr->drm_ptr);
		/* Disable any output a client enabled before tearing down. */
		drm_atomic_helper_shutdown(vcrrr->drm_ptr);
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

/* Static platform device so probe() gets called on module load */
static struct platform_device *vcrrr_pdev;

static int __init vcrrr_init(void)
{
	int ret;

	/* Register the platform driver first */
	ret = platform_driver_register(&vcrrr_platform_driver);
	if (ret) {
		pr_err(DRIVER_NAME ": platform_driver_register failed: %d\n", ret);
		return ret;
	}

	/* Create a platform device to trigger probe */
	vcrrr_pdev = platform_device_register_simple(DRIVER_NAME, -1, NULL, 0);
	if (IS_ERR(vcrrr_pdev)) {
		ret = PTR_ERR(vcrrr_pdev);
		pr_err(DRIVER_NAME ": platform_device_register_simple failed: %d\n", ret);
		platform_driver_unregister(&vcrrr_platform_driver);
		return ret;
	}

	pr_info(DRIVER_NAME ": module loaded\n");
	return 0;
}

static void __exit vcrrr_exit(void)
{
	if (vcrrr_pdev)
		platform_device_unregister(vcrrr_pdev);
	platform_driver_unregister(&vcrrr_platform_driver);
	pr_info(DRIVER_NAME ": module unloaded\n");
}

module_init(vcrrr_init);
module_exit(vcrrr_exit);

MODULE_AUTHOR("Alex Boyce");
MODULE_DESCRIPTION(DRIVER_DESC);
MODULE_LICENSE("GPL");
MODULE_VERSION("0.1.0");
