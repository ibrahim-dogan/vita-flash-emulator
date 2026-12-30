/* RuffleVita: counts failed sceGxm calls, for the renderer to look at, and
 * gives a clear that has no uniform buffer somewhere harmless to write to. */
#define RV_GUARD_C
#include "rv_guard.h"

unsigned int rv_gxm_errors = 0;
/* The last error, and which call it was from: 1 to 4, in the order below. */
int rv_gxm_error = 0;
int rv_gxm_error_from = 0;

static float nowhere[1024] __attribute__((aligned(16)));

static int check(int result, int from) {
	if (result < 0) {
		rv_gxm_errors++;
		rv_gxm_error = result;
		rv_gxm_error_from = from;
	}
	return result;
}

int rv_create_render_target(const SceGxmRenderTargetParams *params, SceGxmRenderTarget **target) {
	int result = check(sceGxmCreateRenderTarget(params, target), 1);
	if (result < 0)
		*target = NULL;
	return result;
}

int rv_begin_scene(SceGxmContext *context, unsigned int flags, const SceGxmRenderTarget *target,
	const SceGxmValidRegion *region, SceGxmSyncObject *vertex_sync, SceGxmSyncObject *fragment_sync,
	const SceGxmColorSurface *color, const SceGxmDepthStencilSurface *depth_stencil) {
	return check(sceGxmBeginScene(context, flags, target, region, vertex_sync, fragment_sync, color, depth_stencil), 2);
}

int rv_reserve_vertex(SceGxmContext *context, void **buffer) {
	int result = check(sceGxmReserveVertexDefaultUniformBuffer(context, buffer), 3);
	if (result < 0)
		*buffer = nowhere;
	return result;
}

int rv_reserve_fragment(SceGxmContext *context, void **buffer) {
	int result = check(sceGxmReserveFragmentDefaultUniformBuffer(context, buffer), 4);
	if (result < 0)
		*buffer = nowhere;
	return result;
}
