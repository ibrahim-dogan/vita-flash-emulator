/* RuffleVita: vitaGL ignores errors of these calls, then writes through
 * pointers it never got. See rv_guard.c. */
#ifndef RV_GUARD_H
#define RV_GUARD_H
#include <psp2/gxm.h>
#ifdef __cplusplus
extern "C" {
#endif
int rv_create_render_target(const SceGxmRenderTargetParams *params, SceGxmRenderTarget **target);
int rv_begin_scene(SceGxmContext *context, unsigned int flags, const SceGxmRenderTarget *target,
	const SceGxmValidRegion *region, SceGxmSyncObject *vertex_sync, SceGxmSyncObject *fragment_sync,
	const SceGxmColorSurface *color, const SceGxmDepthStencilSurface *depth_stencil);
int rv_reserve_vertex(SceGxmContext *context, void **buffer);
int rv_reserve_fragment(SceGxmContext *context, void **buffer);
#ifdef __cplusplus
}
#endif
#ifndef RV_GUARD_C
#define sceGxmCreateRenderTarget rv_create_render_target
#define sceGxmBeginScene rv_begin_scene
#define sceGxmReserveVertexDefaultUniformBuffer rv_reserve_vertex
#define sceGxmReserveFragmentDefaultUniformBuffer rv_reserve_fragment
#endif
#endif
