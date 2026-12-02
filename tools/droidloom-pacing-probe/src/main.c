// Pacing probe: a Vulkan app that renders without pause, with a known CPU and
// GPU load, and reports once a second how its frames were paced.
//
// Its frames take the same path a game's do (Vulkan WSI, BLASTBufferQueue,
// the frame lane, the presenter, the compositor), so a lost frame here is a
// lost frame of the pipeline, not of a game. Settings are intent extras, all
// integers:
//
//   fps      target frame rate, also given to ANativeWindow_setFrameRate (60)
//   pace     0: present as fast as FIFO lets it; 1: one frame every whole
//            number of vsyncs, as Swappy; 2: one frame every 1/fps seconds
//            on the app's own clock, as a game timing itself (0)
//   images   swapchain images (3)
//   gpu      dependent sin/cos steps per pixel (0)
//   cpu      render-thread work per frame, in units of 1000 ALU steps (0)
//   threads  worker threads, each doing `work` units per frame alongside (0)
//   work     units per worker per frame (0)
//   spin     render-thread busy wait per frame in microseconds, a fixed time
//            whatever the clock, to set a frame's CPU time exactly (0)
//   heavy    a heavy frame does this many percent more CPU work (0)
//   every    one frame in this many, at random, is heavy (4)
//   flip     every this many seconds, ask ANativeWindow_setFrameRate for half
//            the target and back, as Endfield does while loading (0: never)
//
// One log line a second, tag "pacingprobe": frames, frames that came more than
// 1.5 target periods after the previous one, CPU time per frame, waits, and,
// where VK_GOOGLE_display_timing reports it, when frames actually reached the
// display and how many target periods repeated a frame.

#include <android/choreographer.h>
#include <android/log.h>
#include <android/native_window.h>
#include <android/window.h>
#include <android_native_app_glue.h>
#include <jni.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define VK_USE_PLATFORM_ANDROID_KHR
#include <vulkan/vulkan.h>

#define TAG "pacingprobe"
#define LOGI(...) __android_log_print(ANDROID_LOG_INFO, TAG, __VA_ARGS__)
#define LOGE(...) __android_log_print(ANDROID_LOG_ERROR, TAG, __VA_ARGS__)
#define CHECK(x)                                                         \
  do {                                                                   \
    VkResult r_ = (x);                                                   \
    if (r_ != VK_SUCCESS) {                                              \
      LOGE("%s:%d %s = %d", __FILE__, __LINE__, #x, r_);                 \
      abort();                                                           \
    }                                                                    \
  } while (0)

#define MAX_IMAGES 8
#define IN_FLIGHT 2

static const uint32_t vert_spv[] =
#include "probe.vert.inc"
    ;
static const uint32_t frag_spv[] =
#include "probe.frag.inc"
    ;

static struct {
  int fps, pace, images, gpu, cpu, threads, work, spin, flip, heavy, every;
} cfg;

static int64_t now_ns(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000000000LL + t.tv_nsec;
}

static int64_t frame_period(void) {
  return 1000000000LL / (cfg.fps > 0 ? cfg.fps : 60);
}

// Fixed work, not fixed time: at a lower clock it takes longer, as a game's
// frame does.
static volatile uint64_t sink;
static void burn(int units) {
  uint64_t x = 0x9E3779B97F4A7C15ull;
  for (int64_t i = 0; i < (int64_t)units * 1000; i++)
    x = (x * 6364136223846793005ull + 1442695040888963407ull) ^ (x >> 29);
  sink = x;
}

static pthread_mutex_t wmu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t wgo = PTHREAD_COND_INITIALIZER;
static pthread_cond_t wdone = PTHREAD_COND_INITIALIZER;
static uint64_t wgen;
static int wleft;
static int frame_scale = 100;

static void *worker(void *arg) {
  (void)arg;
  uint64_t seen = 0;
  for (;;) {
    pthread_mutex_lock(&wmu);
    while (wgen == seen) pthread_cond_wait(&wgo, &wmu);
    seen = wgen;
    int scale = frame_scale;
    pthread_mutex_unlock(&wmu);
    burn(cfg.work * scale / 100);
    pthread_mutex_lock(&wmu);
    if (--wleft == 0) pthread_cond_signal(&wdone);
    pthread_mutex_unlock(&wmu);
  }
  return NULL;
}

static uint32_t heavy_frames;

static void cpu_frame(void) {
  // A game's frames differ: now and then one does more work, and the
  // clock has to rise within that frame for it to make its refresh.
  static uint64_t rng = 0x2545F4914F6CDD1Dull;
  rng ^= rng << 13;
  rng ^= rng >> 7;
  rng ^= rng << 17;
  int scale = 100;
  if (cfg.heavy > 0 && cfg.every > 0 && rng % (uint64_t)cfg.every == 0) {
    scale += cfg.heavy;
    heavy_frames++;
  }
  if (cfg.threads > 0) {
    pthread_mutex_lock(&wmu);
    wleft = cfg.threads;
    frame_scale = scale;
    wgen++;
    pthread_cond_broadcast(&wgo);
    pthread_mutex_unlock(&wmu);
  }
  burn(cfg.cpu * scale / 100);
  if (cfg.spin > 0) {
    int64_t end = now_ns() + cfg.spin * 1000LL;
    while (now_ns() < end) {
    }
  }
  if (cfg.threads > 0) {
    pthread_mutex_lock(&wmu);
    while (wleft) pthread_cond_wait(&wdone, &wmu);
    pthread_mutex_unlock(&wmu);
  }
}

// ---- Vulkan ----

static VkInstance inst;
static VkPhysicalDevice phys;
static VkDevice dev;
static VkQueue queue;
static uint32_t qfam;
static bool has_timing;
static PFN_vkGetPastPresentationTimingGOOGLE get_past;
static PFN_vkGetRefreshCycleDurationGOOGLE get_refresh;

static VkSurfaceKHR surface;
static VkSwapchainKHR swapchain;
static VkExtent2D extent;
static uint32_t nimages;
static VkImageView views[MAX_IMAGES];
static VkFramebuffer fbs[MAX_IMAGES];
static VkSemaphore done_sem[MAX_IMAGES];

static VkFormat pipe_format = VK_FORMAT_UNDEFINED;
static VkRenderPass pass;
static VkPipelineLayout layout;
static VkPipeline pipe;

static VkCommandPool pool;
static VkCommandBuffer cmds[IN_FLIGHT];
static VkFence fences[IN_FLIGHT];
static VkSemaphore acq_sem[IN_FLIGHT];
static VkQueryPool queries;
static bool query_written[IN_FLIGHT];
static double ts_period;
static uint32_t frame_no;
static bool need_recreate;

static void init_device(void) {
  const char *iext[] = {"VK_KHR_surface", "VK_KHR_android_surface"};
  VkApplicationInfo ai = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
                          .pApplicationName = TAG,
                          .apiVersion = VK_API_VERSION_1_1};
  VkInstanceCreateInfo ic = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
                             .pApplicationInfo = &ai,
                             .enabledExtensionCount = 2,
                             .ppEnabledExtensionNames = iext};
  CHECK(vkCreateInstance(&ic, NULL, &inst));

  uint32_t n = 1;
  VkResult r = vkEnumeratePhysicalDevices(inst, &n, &phys);
  if ((r != VK_SUCCESS && r != VK_INCOMPLETE) || n == 0) {
    LOGE("no Vulkan device");
    abort();
  }
  VkPhysicalDeviceProperties props;
  vkGetPhysicalDeviceProperties(phys, &props);

  uint32_t nq = 0;
  vkGetPhysicalDeviceQueueFamilyProperties(phys, &nq, NULL);
  VkQueueFamilyProperties qp[16];
  if (nq > 16) nq = 16;
  vkGetPhysicalDeviceQueueFamilyProperties(phys, &nq, qp);
  for (qfam = 0; qfam < nq; qfam++)
    if (qp[qfam].queueFlags & VK_QUEUE_GRAPHICS_BIT) break;

  uint32_t ne = 0;
  vkEnumerateDeviceExtensionProperties(phys, NULL, &ne, NULL);
  VkExtensionProperties *ep = calloc(ne, sizeof *ep);
  vkEnumerateDeviceExtensionProperties(phys, NULL, &ne, ep);
  for (uint32_t i = 0; i < ne; i++)
    if (!strcmp(ep[i].extensionName, "VK_GOOGLE_display_timing")) has_timing = true;
  free(ep);

  const char *dext[2] = {"VK_KHR_swapchain", "VK_GOOGLE_display_timing"};
  float prio = 1.0f;
  VkDeviceQueueCreateInfo qc = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                                .queueFamilyIndex = qfam,
                                .queueCount = 1,
                                .pQueuePriorities = &prio};
  VkDeviceCreateInfo dc = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
                           .queueCreateInfoCount = 1,
                           .pQueueCreateInfos = &qc,
                           .enabledExtensionCount = has_timing ? 2 : 1,
                           .ppEnabledExtensionNames = dext};
  CHECK(vkCreateDevice(phys, &dc, NULL, &dev));
  vkGetDeviceQueue(dev, qfam, 0, &queue);
  if (has_timing) {
    get_past = (PFN_vkGetPastPresentationTimingGOOGLE)vkGetDeviceProcAddr(
        dev, "vkGetPastPresentationTimingGOOGLE");
    get_refresh = (PFN_vkGetRefreshCycleDurationGOOGLE)vkGetDeviceProcAddr(
        dev, "vkGetRefreshCycleDurationGOOGLE");
    has_timing = get_past && get_refresh;
  }

  VkCommandPoolCreateInfo pc = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                                .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
                                .queueFamilyIndex = qfam};
  CHECK(vkCreateCommandPool(dev, &pc, NULL, &pool));
  VkCommandBufferAllocateInfo ca = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                                    .commandPool = pool,
                                    .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                                    .commandBufferCount = IN_FLIGHT};
  CHECK(vkAllocateCommandBuffers(dev, &ca, cmds));
  // Two timestamps per frame in flight: when the GPU started and finished it.
  VkQueryPoolCreateInfo qpc = {.sType = VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
                               .queryType = VK_QUERY_TYPE_TIMESTAMP,
                               .queryCount = 2 * IN_FLIGHT};
  CHECK(vkCreateQueryPool(dev, &qpc, NULL, &queries));
  ts_period = props.limits.timestampPeriod;
  for (int i = 0; i < IN_FLIGHT; i++) {
    VkFenceCreateInfo fc = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
                            .flags = VK_FENCE_CREATE_SIGNALED_BIT};
    CHECK(vkCreateFence(dev, &fc, NULL, &fences[i]));
    VkSemaphoreCreateInfo sc = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    CHECK(vkCreateSemaphore(dev, &sc, NULL, &acq_sem[i]));
  }
  LOGI("device %s, display timing %s", props.deviceName, has_timing ? "yes" : "no");
}

static VkShaderModule shader(const uint32_t *code, size_t size) {
  VkShaderModuleCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
                                 .codeSize = size,
                                 .pCode = code};
  VkShaderModule m;
  CHECK(vkCreateShaderModule(dev, &ci, NULL, &m));
  return m;
}

static void build_pipeline(VkFormat format) {
  if (pipe) {
    vkDestroyPipeline(dev, pipe, NULL);
    vkDestroyPipelineLayout(dev, layout, NULL);
    vkDestroyRenderPass(dev, pass, NULL);
  }
  VkAttachmentDescription att = {.format = format,
                                 .samples = VK_SAMPLE_COUNT_1_BIT,
                                 .loadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
                                 .storeOp = VK_ATTACHMENT_STORE_OP_STORE,
                                 .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
                                 .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE,
                                 .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
                                 .finalLayout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR};
  VkAttachmentReference ref = {0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
  VkSubpassDescription sub = {.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS,
                              .colorAttachmentCount = 1,
                              .pColorAttachments = &ref};
  VkSubpassDependency dep = {.srcSubpass = VK_SUBPASS_EXTERNAL,
                             .dstSubpass = 0,
                             .srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                             .dstStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                             .dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT};
  VkRenderPassCreateInfo rp = {.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO,
                               .attachmentCount = 1,
                               .pAttachments = &att,
                               .subpassCount = 1,
                               .pSubpasses = &sub,
                               .dependencyCount = 1,
                               .pDependencies = &dep};
  CHECK(vkCreateRenderPass(dev, &rp, NULL, &pass));

  VkPushConstantRange pcr = {VK_SHADER_STAGE_FRAGMENT_BIT, 0, 16};
  VkPipelineLayoutCreateInfo lc = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
                                   .pushConstantRangeCount = 1,
                                   .pPushConstantRanges = &pcr};
  CHECK(vkCreatePipelineLayout(dev, &lc, NULL, &layout));

  VkShaderModule vs = shader(vert_spv, sizeof vert_spv);
  VkShaderModule fs = shader(frag_spv, sizeof frag_spv);
  VkPipelineShaderStageCreateInfo stages[2] = {
      {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
       .stage = VK_SHADER_STAGE_VERTEX_BIT,
       .module = vs,
       .pName = "main"},
      {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
       .stage = VK_SHADER_STAGE_FRAGMENT_BIT,
       .module = fs,
       .pName = "main"}};
  VkPipelineVertexInputStateCreateInfo vi = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO};
  VkPipelineInputAssemblyStateCreateInfo ia = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
      .topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST};
  VkPipelineViewportStateCreateInfo vp = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
      .viewportCount = 1,
      .scissorCount = 1};
  VkPipelineRasterizationStateCreateInfo rs = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
      .polygonMode = VK_POLYGON_MODE_FILL,
      .cullMode = VK_CULL_MODE_NONE,
      .lineWidth = 1.0f};
  VkPipelineMultisampleStateCreateInfo ms = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
      .rasterizationSamples = VK_SAMPLE_COUNT_1_BIT};
  VkPipelineColorBlendAttachmentState cba = {.colorWriteMask = 0xf};
  VkPipelineColorBlendStateCreateInfo cb = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
      .attachmentCount = 1,
      .pAttachments = &cba};
  VkDynamicState dyn[2] = {VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR};
  VkPipelineDynamicStateCreateInfo ds = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
      .dynamicStateCount = 2,
      .pDynamicStates = dyn};
  VkGraphicsPipelineCreateInfo gp = {.sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
                                     .stageCount = 2,
                                     .pStages = stages,
                                     .pVertexInputState = &vi,
                                     .pInputAssemblyState = &ia,
                                     .pViewportState = &vp,
                                     .pRasterizationState = &rs,
                                     .pMultisampleState = &ms,
                                     .pColorBlendState = &cb,
                                     .pDynamicState = &ds,
                                     .layout = layout,
                                     .renderPass = pass};
  CHECK(vkCreateGraphicsPipelines(dev, VK_NULL_HANDLE, 1, &gp, NULL, &pipe));
  vkDestroyShaderModule(dev, vs, NULL);
  vkDestroyShaderModule(dev, fs, NULL);
  pipe_format = format;
}

static void destroy_targets(void) {
  for (uint32_t i = 0; i < nimages; i++) {
    vkDestroyFramebuffer(dev, fbs[i], NULL);
    vkDestroyImageView(dev, views[i], NULL);
    vkDestroySemaphore(dev, done_sem[i], NULL);
  }
  nimages = 0;
}

static void create_swapchain(ANativeWindow *win) {
  vkDeviceWaitIdle(dev);
  if (!surface) {
    VkAndroidSurfaceCreateInfoKHR sc = {.sType = VK_STRUCTURE_TYPE_ANDROID_SURFACE_CREATE_INFO_KHR,
                                        .window = win};
    CHECK(vkCreateAndroidSurfaceKHR(inst, &sc, NULL, &surface));
    VkBool32 ok = VK_FALSE;
    vkGetPhysicalDeviceSurfaceSupportKHR(phys, qfam, surface, &ok);
    if (!ok) {
      LOGE("queue family %u cannot present", qfam);
      abort();
    }
  }
  VkSurfaceCapabilitiesKHR caps;
  CHECK(vkGetPhysicalDeviceSurfaceCapabilitiesKHR(phys, surface, &caps));
  uint32_t nf = 0;
  vkGetPhysicalDeviceSurfaceFormatsKHR(phys, surface, &nf, NULL);
  VkSurfaceFormatKHR fmts[32];
  if (nf > 32) nf = 32;
  vkGetPhysicalDeviceSurfaceFormatsKHR(phys, surface, &nf, fmts);
  VkSurfaceFormatKHR fmt = fmts[0];
  for (uint32_t i = 0; i < nf; i++)
    if (fmts[i].format == VK_FORMAT_R8G8B8A8_UNORM) {
      fmt = fmts[i];
      break;
    }

  // Render in the display's orientation, as a game with pre-rotation does:
  // the compositor then rotates nothing.
  extent = caps.currentExtent;
  if (caps.currentTransform &
      (VK_SURFACE_TRANSFORM_ROTATE_90_BIT_KHR | VK_SURFACE_TRANSFORM_ROTATE_270_BIT_KHR)) {
    uint32_t w = extent.width;
    extent.width = extent.height;
    extent.height = w;
  }
  uint32_t want = cfg.images;
  if (want < caps.minImageCount) want = caps.minImageCount;
  if (caps.maxImageCount && want > caps.maxImageCount) want = caps.maxImageCount;
  VkCompositeAlphaFlagBitsKHR alpha =
      (caps.supportedCompositeAlpha & VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR)
          ? VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR
          : VK_COMPOSITE_ALPHA_INHERIT_BIT_KHR;

  VkSwapchainKHR old = swapchain;
  VkSwapchainCreateInfoKHR ci = {.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR,
                                 .surface = surface,
                                 .minImageCount = want,
                                 .imageFormat = fmt.format,
                                 .imageColorSpace = fmt.colorSpace,
                                 .imageExtent = extent,
                                 .imageArrayLayers = 1,
                                 .imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT,
                                 .imageSharingMode = VK_SHARING_MODE_EXCLUSIVE,
                                 .preTransform = caps.currentTransform,
                                 .compositeAlpha = alpha,
                                 .presentMode = VK_PRESENT_MODE_FIFO_KHR,
                                 .clipped = VK_TRUE,
                                 .oldSwapchain = old};
  CHECK(vkCreateSwapchainKHR(dev, &ci, NULL, &swapchain));
  if (old) {
    destroy_targets();
    vkDestroySwapchainKHR(dev, old, NULL);
  }
  if (fmt.format != pipe_format) build_pipeline(fmt.format);

  VkImage images[MAX_IMAGES];
  nimages = MAX_IMAGES;
  VkResult r = vkGetSwapchainImagesKHR(dev, swapchain, &nimages, images);
  if (r != VK_SUCCESS && r != VK_INCOMPLETE) CHECK(r);
  for (uint32_t i = 0; i < nimages; i++) {
    VkImageViewCreateInfo vc = {.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                                .image = images[i],
                                .viewType = VK_IMAGE_VIEW_TYPE_2D,
                                .format = fmt.format,
                                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    CHECK(vkCreateImageView(dev, &vc, NULL, &views[i]));
    VkFramebufferCreateInfo fc = {.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO,
                                  .renderPass = pass,
                                  .attachmentCount = 1,
                                  .pAttachments = &views[i],
                                  .width = extent.width,
                                  .height = extent.height,
                                  .layers = 1};
    CHECK(vkCreateFramebuffer(dev, &fc, NULL, &fbs[i]));
    VkSemaphoreCreateInfo sc = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    CHECK(vkCreateSemaphore(dev, &sc, NULL, &done_sem[i]));
  }
  uint64_t refresh = 0;
  if (has_timing) {
    VkRefreshCycleDurationGOOGLE rc = {0};
    if (get_refresh(dev, swapchain, &rc) == VK_SUCCESS) refresh = rc.refreshDuration;
  }
  LOGI("swapchain %ux%u format %d images %u (min %u) transform %d refresh %.2f ms",
       extent.width, extent.height, fmt.format, nimages, caps.minImageCount,
       caps.currentTransform, refresh / 1e6);
}

static void destroy_swapchain(void) {
  if (!dev) return;
  vkDeviceWaitIdle(dev);
  destroy_targets();
  if (swapchain) vkDestroySwapchainKHR(dev, swapchain, NULL);
  if (surface) vkDestroySurfaceKHR(inst, surface, NULL);
  swapchain = VK_NULL_HANDLE;
  surface = VK_NULL_HANDLE;
}

// ---- Statistics, one line a second ----

static struct {
  int64_t start, last_present, last_actual;
  uint32_t frames, late, shown, held, dlate, nonzero;
  int64_t cpu_sum, cpu_max, work_sum, fence_max, acq_max, gap_max, dgap_max;
  uint32_t gpu_n;
  double gpu_sum, gpu_max;
} st;

static void stats_reset(int64_t t) {
  int64_t last_present = st.last_present, last_actual = st.last_actual;
  memset(&st, 0, sizeof st);
  st.start = t;
  st.last_present = last_present;
  st.last_actual = last_actual;
}

static int64_t vsync_period;

static void stats_flush(int64_t t) {
  if (t - st.start < 1000000000LL) return;
  char disp[160] = "display n/a";
  if (has_timing)
    snprintf(disp, sizeof disp, "display shown %u held %u late %u maxgap %.1f%s", st.shown,
             st.held, st.dlate, st.dgap_max / 1e6, st.shown && !st.nonzero ? " (no times)" : "");
  LOGI("frames %u (heavy %u) late %u maxgap %.1f | cpu avg %.2f max %.2f work %.2f | gpu avg %.2f max %.2f | fence max %.2f "
       "acquire max %.2f | vsync %.2f | %s",
       st.frames, heavy_frames, st.late, st.gap_max / 1e6, st.frames ? st.cpu_sum / 1e6 / st.frames : 0,
       st.cpu_max / 1e6, st.frames ? st.work_sum / 1e6 / st.frames : 0,
       st.gpu_n ? st.gpu_sum / st.gpu_n : 0, st.gpu_max, st.fence_max / 1e6,
       st.acq_max / 1e6, vsync_period / 1e6, disp);
  heavy_frames = 0;
  stats_reset(t);
}

static void read_display_times(void) {
  uint32_t n = 0;
  if (get_past(dev, swapchain, &n, NULL) != VK_SUCCESS || !n) return;
  VkPastPresentationTimingGOOGLE past[16];
  if (n > 16) n = 16;
  if (get_past(dev, swapchain, &n, past) != VK_SUCCESS && n == 0) return;
  int64_t fp = frame_period();
  for (uint32_t i = 0; i < n; i++) {
    int64_t actual = (int64_t)past[i].actualPresentTime;
    st.shown++;
    if (!actual) continue;
    st.nonzero++;
    if (st.last_actual) {
      int64_t gap = actual - st.last_actual;
      int64_t periods = (gap + fp / 2) / fp;
      if (periods > 1) st.held += periods - 1;
      if (gap * 2 > fp * 3) st.dlate++;
      if (gap > st.dgap_max) st.dgap_max = gap;
    }
    st.last_actual = actual;
  }
}

static void draw(void) {
  int64_t t0 = now_ns();
  cpu_frame();
  int64_t t1 = now_ns();

  uint32_t c = frame_no % IN_FLIGHT;
  vkWaitForFences(dev, 1, &fences[c], VK_TRUE, UINT64_MAX);
  int64_t t2 = now_ns();
  uint32_t idx;
  VkResult r = vkAcquireNextImageKHR(dev, swapchain, UINT64_MAX, acq_sem[c], VK_NULL_HANDLE, &idx);
  if (r == VK_ERROR_OUT_OF_DATE_KHR) {
    need_recreate = true;
    return;
  }
  if (r != VK_SUCCESS && r != VK_SUBOPTIMAL_KHR) CHECK(r);
  int64_t t3 = now_ns();
  vkResetFences(dev, 1, &fences[c]);
  if (query_written[c]) {
    uint64_t ts[2];
    if (vkGetQueryPoolResults(dev, queries, 2 * c, 2, sizeof ts, ts, sizeof ts[0],
                              VK_QUERY_RESULT_64_BIT) == VK_SUCCESS) {
      double ms = (double)(ts[1] - ts[0]) * ts_period / 1e6;
      st.gpu_n++;
      st.gpu_sum += ms;
      if (ms > st.gpu_max) st.gpu_max = ms;
    }
  }

  VkCommandBuffer cmd = cmds[c];
  vkResetCommandBuffer(cmd, 0);
  VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                 .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
  vkBeginCommandBuffer(cmd, &bi);
  VkRenderPassBeginInfo rb = {.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO,
                              .renderPass = pass,
                              .framebuffer = fbs[idx],
                              .renderArea = {{0, 0}, extent}};
  vkCmdResetQueryPool(cmd, queries, 2 * c, 2);
  vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, queries, 2 * c);
  vkCmdBeginRenderPass(cmd, &rb, VK_SUBPASS_CONTENTS_INLINE);
  vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, pipe);
  VkViewport vp = {0, 0, (float)extent.width, (float)extent.height, 0, 1};
  VkRect2D sc = {{0, 0}, extent};
  vkCmdSetViewport(cmd, 0, 1, &vp);
  vkCmdSetScissor(cmd, 0, 1, &sc);
  struct {
    uint32_t frame, iters;
    float w, h;
  } pc = {frame_no, (uint32_t)cfg.gpu, (float)extent.width, (float)extent.height};
  vkCmdPushConstants(cmd, layout, VK_SHADER_STAGE_FRAGMENT_BIT, 0, sizeof pc, &pc);
  vkCmdDraw(cmd, 3, 1, 0, 0);
  vkCmdEndRenderPass(cmd);
  vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, queries, 2 * c + 1);
  query_written[c] = true;
  vkEndCommandBuffer(cmd);

  VkPipelineStageFlags ws = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
  VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
                     .waitSemaphoreCount = 1,
                     .pWaitSemaphores = &acq_sem[c],
                     .pWaitDstStageMask = &ws,
                     .commandBufferCount = 1,
                     .pCommandBuffers = &cmd,
                     .signalSemaphoreCount = 1,
                     .pSignalSemaphores = &done_sem[idx]};
  CHECK(vkQueueSubmit(queue, 1, &si, fences[c]));

  VkPresentTimeGOOGLE pt = {.presentID = frame_no, .desiredPresentTime = 0};
  VkPresentTimesInfoGOOGLE pti = {.sType = VK_STRUCTURE_TYPE_PRESENT_TIMES_INFO_GOOGLE,
                                  .swapchainCount = 1,
                                  .pTimes = &pt};
  VkPresentInfoKHR pi = {.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
                         .pNext = has_timing ? &pti : NULL,
                         .waitSemaphoreCount = 1,
                         .pWaitSemaphores = &done_sem[idx],
                         .swapchainCount = 1,
                         .pSwapchains = &swapchain,
                         .pImageIndices = &idx};
  r = vkQueuePresentKHR(queue, &pi);
  if (r == VK_ERROR_OUT_OF_DATE_KHR || r == VK_SUBOPTIMAL_KHR) need_recreate = true;
  else if (r != VK_SUCCESS) CHECK(r);
  int64_t t4 = now_ns();
  frame_no++;

  st.frames++;
  int64_t cpu = (t1 - t0) + (t4 - t3);
  st.cpu_sum += cpu;
  if (cpu > st.cpu_max) st.cpu_max = cpu;
  st.work_sum += t1 - t0;
  if (t2 - t1 > st.fence_max) st.fence_max = t2 - t1;
  if (t3 - t2 > st.acq_max) st.acq_max = t3 - t2;
  if (st.last_present) {
    int64_t gap = t4 - st.last_present;
    if (gap * 2 > frame_period() * 3) st.late++;
    if (gap > st.gap_max) st.gap_max = gap;
  }
  st.last_present = t4;
  if (has_timing) read_display_times();
  stats_flush(t4);
}

// ---- Pacing on Choreographer ----

static AChoreographer *chor;
static bool vsync_pending;
static int64_t vsync_time, vsync_prev, next_due;

static void on_vsync(int64_t t, void *data) {
  (void)data;
  if (vsync_prev) {
    int64_t dt = t - vsync_prev;
    if (!vsync_period) vsync_period = dt;
    else if (dt * 2 < vsync_period * 3) vsync_period = (vsync_period * 7 + dt) / 8;
  }
  vsync_prev = t;
  vsync_time = t;
  vsync_pending = true;
  AChoreographer_postFrameCallback64(chor, on_vsync, NULL);
}

static void on_refresh_rate(int64_t period, void *data) {
  (void)data;
  vsync_period = period;
  LOGI("refresh period %.2f ms", period / 1e6);
}

// One frame every whole number of vsyncs nearest the target period, counted
// from the vsync that started the last frame, as Swappy's swap interval: a
// 60 fps target renders every vsync at 60 Hz and every second one at 120 Hz.
static bool vsync_due(void) {
  if (!vsync_pending) return false;
  vsync_pending = false;
  int64_t fp = frame_period();
  int64_t vp = vsync_period ? vsync_period : fp;
  int64_t interval = (fp + vp / 2) / vp;
  if (interval < 1) interval = 1;
  if (next_due && vsync_time + vp / 2 < next_due) return false;
  next_due = vsync_time + interval * vp;
  return true;
}

// A frame every 1/fps seconds of CLOCK_MONOTONIC, whatever the display does:
// on a panel slightly faster than the target this falls one refresh behind
// now and then, as a game that times its own frames does.
static bool timer_due(void) {
  static int64_t tick;
  int64_t fp = frame_period(), t = now_ns();
  if (!tick || t - tick > fp) tick = t;
  struct timespec ts = {tick / 1000000000LL, tick % 1000000000LL};
  clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &ts, NULL);
  tick += fp;
  return true;
}

// ---- Activity ----

static int extra(struct android_app *app, JNIEnv *env, const char *name, int def) {
  jobject act = app->activity->clazz;
  jclass ac = (*env)->GetObjectClass(env, act);
  jmethodID gi = (*env)->GetMethodID(env, ac, "getIntent", "()Landroid/content/Intent;");
  jobject intent = (*env)->CallObjectMethod(env, act, gi);
  jclass ic = (*env)->GetObjectClass(env, intent);
  jmethodID ge = (*env)->GetMethodID(env, ic, "getIntExtra", "(Ljava/lang/String;I)I");
  jstring js = (*env)->NewStringUTF(env, name);
  int v = (*env)->CallIntMethod(env, intent, ge, js, def);
  (*env)->DeleteLocalRef(env, js);
  (*env)->DeleteLocalRef(env, ic);
  (*env)->DeleteLocalRef(env, intent);
  (*env)->DeleteLocalRef(env, ac);
  return v;
}

static void read_config(struct android_app *app) {
  JNIEnv *env;
  (*app->activity->vm)->AttachCurrentThread(app->activity->vm, &env, NULL);
  cfg.fps = extra(app, env, "fps", 60);
  cfg.pace = extra(app, env, "pace", 0);
  cfg.images = extra(app, env, "images", 3);
  cfg.gpu = extra(app, env, "gpu", 0);
  cfg.cpu = extra(app, env, "cpu", 0);
  cfg.threads = extra(app, env, "threads", 0);
  cfg.work = extra(app, env, "work", 0);
  cfg.spin = extra(app, env, "spin", 0);
  cfg.flip = extra(app, env, "flip", 0);
  cfg.heavy = extra(app, env, "heavy", 0);
  cfg.every = extra(app, env, "every", 4);
  (*app->activity->vm)->DetachCurrentThread(app->activity->vm);
  LOGI("config fps %d pace %d images %d gpu %d cpu %d threads %d work %d spin %d flip %d heavy %d every %d",
       cfg.fps, cfg.pace, cfg.images, cfg.gpu, cfg.cpu, cfg.threads, cfg.work, cfg.spin,
       cfg.flip, cfg.heavy, cfg.every);
}

static bool ready;

static void on_cmd(struct android_app *app, int32_t cmd) {
  switch (cmd) {
    case APP_CMD_INIT_WINDOW:
      if (!app->window) break;
      if (!dev) init_device();
      create_swapchain(app->window);
      if (cfg.fps > 0)
        ANativeWindow_setFrameRate(app->window, (float)cfg.fps,
                                   ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_DEFAULT);
      ready = true;
      stats_reset(now_ns());
      break;
    case APP_CMD_TERM_WINDOW:
      ready = false;
      destroy_swapchain();
      break;
    case APP_CMD_WINDOW_RESIZED:
    case APP_CMD_CONFIG_CHANGED:
      need_recreate = true;
      break;
    default:
      break;
  }
}

void android_main(struct android_app *app) {
  read_config(app);
  for (int i = 0; i < cfg.threads; i++) {
    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
  }
  app->onAppCmd = on_cmd;
  // As a game does: the screen stays on while the probe is shown.
  ANativeActivity_setWindowFlags(app->activity, AWINDOW_FLAG_KEEP_SCREEN_ON |
                                                    AWINDOW_FLAG_FULLSCREEN, 0);
  if (cfg.pace == 1) {
    chor = AChoreographer_getInstance();
    AChoreographer_registerRefreshRateCallback(chor, on_refresh_rate, NULL);
    AChoreographer_postFrameCallback64(chor, on_vsync, NULL);
  }
  for (;;) {
    int timeout = (ready && cfg.pace != 1) ? 0 : -1;
    int events;
    struct android_poll_source *src = NULL;
    int id = ALooper_pollOnce(timeout, NULL, &events, (void **)&src);
    if (id >= 0 && src) src->process(app, src);
    if (app->destroyRequested) {
      destroy_swapchain();
      return;
    }
    if (!ready || !app->window) continue;
    if (need_recreate) {
      need_recreate = false;
      create_swapchain(app->window);
    }
    if (cfg.flip > 0 && cfg.fps > 0) {
      static int64_t last_flip;
      static bool half;
      int64_t t = now_ns();
      if (!last_flip) last_flip = t;
      if (t - last_flip >= cfg.flip * 1000000000LL) {
        last_flip = t;
        half = !half;
        float rate = half ? cfg.fps / 2.0f : (float)cfg.fps;
        ANativeWindow_setFrameRate(app->window, rate, ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_DEFAULT);
        LOGI("asked for %.0f fps", rate);
      }
    }
    if (cfg.pace == 0 || (cfg.pace == 1 && vsync_due()) || (cfg.pace == 2 && timer_due()))
      draw();
  }
}
