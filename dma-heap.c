// SPDX-License-Identifier: GPL-2.0
// The kernel's DMA-BUF heap core and its system heap, as one module. Empty
// where the kernel has them.
#include <linux/module.h>

#if !IS_ENABLED(CONFIG_DMABUF_HEAPS)
#pragma push_macro("module_init")
#undef module_init
#define module_init(start)
#undef subsys_initcall
#define subsys_initcall(start)
#include "core.c"
#include "system_heap.c"
#pragma pop_macro("module_init")

static int __init start(void)
{
	return dma_heap_init() ?: system_heap_create();
}
module_init(start);
MODULE_IMPORT_NS("DMA_BUF");
#endif
MODULE_DESCRIPTION("DMA-BUF system heap");
MODULE_LICENSE("GPL");
