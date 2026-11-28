/* Holds the C layouts that crates/tb-avworker/src/av.rs declares by hand to the headers of the
 * FFmpeg and the libva the worker links: libavutil/hwcontext_cuda.h needs NVIDIA's headers and
 * libavutil/hwcontext_vaapi.h needs libva's, so neither is in the generated bindings.
 * Compiled, not linked or run: the flake check `tb-avworker/hw-layout` (nix/rust.nix). */
#include <stddef.h>
#include <stdint.h>
/* CUcontext and CUstream as libavutil itself was compiled with them (nv-codec-headers); it also
 * defines CUDA_VERSION, which keeps hwcontext_cuda.h from asking for the toolkit's cuda.h. */
#include <ffnvcodec/dynlink_cuda.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_cuda.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/pixfmt.h>
#include <va/va.h>
#include <va/va_drmcommon.h>

#define PTR sizeof(void *)

/* AvCudaDeviceContext { cuda_ctx, stream, internal }: three pointers */
_Static_assert(sizeof(AVCUDADeviceContext) == 3 * PTR, "AVCUDADeviceContext: size");
_Static_assert(offsetof(AVCUDADeviceContext, cuda_ctx) == 0, "AVCUDADeviceContext.cuda_ctx");
_Static_assert(sizeof(((AVCUDADeviceContext *)0)->cuda_ctx) == PTR, "CUcontext is a pointer");

/* AvVaapiFramesContext { attributes: pointer, nb_attributes: int, surface_ids: pointer,
 * nb_surfaces: int } */
_Static_assert(sizeof(AVVAAPIFramesContext) == 4 * PTR, "AVVAAPIFramesContext: size");
_Static_assert(offsetof(AVVAAPIFramesContext, attributes) == 0, "AVVAAPIFramesContext.attributes");
_Static_assert(offsetof(AVVAAPIFramesContext, nb_attributes) == PTR,
               "AVVAAPIFramesContext.nb_attributes");
_Static_assert(sizeof(((AVVAAPIFramesContext *)0)->nb_attributes) == sizeof(int),
               "AVVAAPIFramesContext.nb_attributes is an int");
_Static_assert(offsetof(AVVAAPIFramesContext, surface_ids) == 2 * PTR,
               "AVVAAPIFramesContext.surface_ids");
_Static_assert(offsetof(AVVAAPIFramesContext, nb_surfaces) == 3 * PTR,
               "AVVAAPIFramesContext.nb_surfaces");
_Static_assert(sizeof(VASurfaceID) == sizeof(uint32_t), "VASurfaceID is 32 bits");

/* VaGenericValue { kind: int, value: union of i32, f32, pointer, function pointer } */
_Static_assert(sizeof(VAGenericValue) == 2 * PTR, "VAGenericValue: size");
_Static_assert(sizeof(((VAGenericValue *)0)->type) == sizeof(int), "VAGenericValue.type is an int");
_Static_assert(offsetof(VAGenericValue, value) == PTR, "VAGenericValue.value");
_Static_assert(sizeof(((VAGenericValue *)0)->value) == PTR, "VAGenericValue.value: size");

/* VaSurfaceAttrib { kind: int, flags: u32, value: VaGenericValue } */
_Static_assert(sizeof(VASurfaceAttrib) == 8 + 2 * PTR, "VASurfaceAttrib: size");
_Static_assert(sizeof(((VASurfaceAttrib *)0)->type) == sizeof(int), "VASurfaceAttrib.type is an int");
_Static_assert(offsetof(VASurfaceAttrib, flags) == 4, "VASurfaceAttrib.flags");
_Static_assert(offsetof(VASurfaceAttrib, value) == 8, "VASurfaceAttrib.value");

/* VaDrmFormatModifierList { num_modifiers: u32, modifiers: pointer to u64 } */
_Static_assert(sizeof(VADRMFormatModifierList) == 2 * PTR, "VADRMFormatModifierList: size");
_Static_assert(offsetof(VADRMFormatModifierList, num_modifiers) == 0,
               "VADRMFormatModifierList.num_modifiers");
_Static_assert(offsetof(VADRMFormatModifierList, modifiers) == PTR,
               "VADRMFormatModifierList.modifiers");

/* the constants av.rs names by value */
_Static_assert(VASurfaceAttribDRMFormatModifiers == 9, "VASurfaceAttribDRMFormatModifiers");
_Static_assert(VA_SURFACE_ATTRIB_SETTABLE == 2, "VA_SURFACE_ATTRIB_SETTABLE");
_Static_assert(VAGenericValueTypePointer == 3, "VAGenericValueTypePointer");
_Static_assert(AV_HWACCEL_FLAG_UNSAFE_OUTPUT == 8, "AV_HWACCEL_FLAG_UNSAFE_OUTPUT");

/* the fields are what the worker takes them for */
static void fields(AVCUDADeviceContext *c, CUcontext ctx, AVVAAPIFramesContext *v, VASurfaceAttrib *a,
                   VADRMFormatModifierList *l, uint64_t *modifier, AVFrame *f) {
  c->cuda_ctx = ctx;
  l->num_modifiers = 1;
  l->modifiers = modifier;
  a->type = VASurfaceAttribDRMFormatModifiers;
  a->flags = VA_SURFACE_ATTRIB_SETTABLE;
  a->value.type = VAGenericValueTypePointer;
  a->value.value.p = l;
  v->attributes = a;
  v->nb_attributes = 1;
  /* a VA-API frame carries its surface in data[3], a DRM PRIME frame its descriptor in data[0] */
  (void)(VASurfaceID)(uintptr_t)f->data[3];
  (void)(const AVDRMFrameDescriptor *)f->data[0];
}

int main(void) {
  (void)fields;
  return AV_PIX_FMT_VAAPI != AV_PIX_FMT_NONE && AV_PIX_FMT_DRM_PRIME != AV_PIX_FMT_NONE ? 0 : 1;
}
