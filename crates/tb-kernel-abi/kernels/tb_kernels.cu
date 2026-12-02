// Device image of the encoder kernels: nvcc -ptx compiles this file for sm_75 and later with the
// flags of nix/kernels.nix (nvflags); the driver compiles the PTX for the card at load.
// nix/kernels.nix checks that every kernel of tb_kernel_list.h is in the image.
#include "kernels.h"
#include "pipe_kernels.h"
