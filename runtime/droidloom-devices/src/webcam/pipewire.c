// SPDX-License-Identifier: GPL-3.0-or-later
// Narrow ABI over PipeWire for the broker's webcams: the camera nodes the
// Camera portal's remote shows, the formats each offers, and one stream per
// open camera whose newest buffer the broker reads in place. Pixel work and
// policy stay in Rust.
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <linux/dma-buf.h>
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <spa/param/buffers.h>
#include <spa/pod/iter.h>
#include <spa/utils/result.h>

// Formats the broker converts, as Rust's `Format` numbers them.
enum dlc_format {
    DLC_BGRA = 1, DLC_BGRX, DLC_RGBA, DLC_RGBX, DLC_YUY2, DLC_UYVY, DLC_NV12, DLC_I420, DLC_MJPG,
};

// fps_num is 0 for a camera that states no rate.
struct dlc_mode { uint32_t format, width, height, fps_num, fps_den; };
struct dlc_modes { struct dlc_mode *list; size_t count, capacity; };

struct dlc_node {
    struct spa_list link;
    uint32_t id;
    char *serial, *name, *description, *location;
    struct pw_proxy *proxy;
    struct spa_hook listener, proxy_listener;
    struct dlc_modes modes;
};

struct dlc_core {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct spa_hook core_listener, registry_listener;
    struct spa_list nodes;
    struct spa_list streams;
    int pending, done;
    int error;
    // Bumped whenever a camera comes, goes or its formats arrive.
    uint64_t generation;
};

#define MAX_BUFFERS 16
struct dlc_mapping { struct pw_buffer *buffer; void *data; size_t size; };

struct dlc_stream {
    struct spa_list link;
    struct dlc_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;
    uint32_t target, format, width, height;
    int eventfd;
    int error;
    struct pw_buffer *newest;
    struct dlc_mapping mappings[MAX_BUFFERS];
};

// One buffer as Rust reads it: up to four planes.
struct dlc_plane { const uint8_t *data; uint32_t size; int32_t stride; };
struct dlc_frame {
    uint32_t format, width, height, planes;
    struct dlc_plane plane[4];
};

static void wake(int fd) {
    uint64_t one = 1;
    if (fd >= 0) (void)!write(fd, &one, sizeof(one));
}

static uint32_t format_of(uint32_t subtype, uint32_t video) {
    if (subtype == SPA_MEDIA_SUBTYPE_mjpg) return DLC_MJPG;
    if (subtype != SPA_MEDIA_SUBTYPE_raw) return 0;
    switch (video) {
    case SPA_VIDEO_FORMAT_BGRA: return DLC_BGRA;
    case SPA_VIDEO_FORMAT_BGRx: return DLC_BGRX;
    case SPA_VIDEO_FORMAT_RGBA: return DLC_RGBA;
    case SPA_VIDEO_FORMAT_RGBx: return DLC_RGBX;
    case SPA_VIDEO_FORMAT_YUY2: return DLC_YUY2;
    case SPA_VIDEO_FORMAT_UYVY: return DLC_UYVY;
    case SPA_VIDEO_FORMAT_NV12: return DLC_NV12;
    case SPA_VIDEO_FORMAT_I420: return DLC_I420;
    default: return 0;
    }
}

static uint32_t video_of(uint32_t format) {
    switch (format) {
    case DLC_BGRA: return SPA_VIDEO_FORMAT_BGRA;
    case DLC_BGRX: return SPA_VIDEO_FORMAT_BGRx;
    case DLC_RGBA: return SPA_VIDEO_FORMAT_RGBA;
    case DLC_RGBX: return SPA_VIDEO_FORMAT_RGBx;
    case DLC_YUY2: return SPA_VIDEO_FORMAT_YUY2;
    case DLC_UYVY: return SPA_VIDEO_FORMAT_UYVY;
    case DLC_NV12: return SPA_VIDEO_FORMAT_NV12;
    case DLC_I420: return SPA_VIDEO_FORMAT_I420;
    default: return SPA_VIDEO_FORMAT_UNKNOWN;
    }
}

// The values a property of `type` offers, with the choice kind: the one
// value, an enum's default then its alternatives, or a range's or step's
// default, minimum and maximum.
static const void *choices(const struct spa_pod *pod, uint32_t type, uint32_t *count, uint32_t *kind) {
    uint32_t n = 0, choice = SPA_CHOICE_None;
    const struct spa_pod *value = spa_pod_get_values(pod, &n, &choice);
    if (value == NULL || n == 0 || SPA_POD_TYPE(value) != type) return NULL;
    *kind = choice;
    *count = n;
    return SPA_POD_BODY_CONST(value);
}

// The alternatives of a None or Enum choice, skipping an enum's default.
static uint32_t first_alternative(uint32_t kind, uint32_t count) {
    return kind == SPA_CHOICE_Enum && count > 1 ? 1 : 0;
}

static void add_mode(struct dlc_modes *modes, uint32_t format, uint32_t width, uint32_t height,
        struct spa_fraction rate) {
    if (format == 0 || width == 0 || height == 0) return;
    for (size_t i = 0; i < modes->count; i++) {
        struct dlc_mode *m = &modes->list[i];
        if (m->format == format && m->width == width && m->height == height) {
            if ((uint64_t)rate.num * m->fps_den > (uint64_t)m->fps_num * rate.denom) {
                m->fps_num = rate.num;
                m->fps_den = rate.denom;
            }
            return;
        }
    }
    if (modes->count == modes->capacity) {
        size_t capacity = modes->capacity ? modes->capacity * 2 : 16;
        if (capacity > 4096) return;
        struct dlc_mode *list = realloc(modes->list, capacity * sizeof(*list));
        if (list == NULL) return;
        modes->list = list;
        modes->capacity = capacity;
    }
    modes->list[modes->count++] = (struct dlc_mode){ format, width, height, rate.num, rate.denom };
}

// The fastest rate a framerate property offers; 0/0 for none.
static struct spa_fraction fastest(const struct spa_pod *pod) {
    struct spa_fraction best = { 0, 0 };
    uint32_t n, kind;
    const struct spa_fraction *values = choices(pod, SPA_TYPE_Fraction, &n, &kind);
    if (values == NULL) return best;
    if ((kind == SPA_CHOICE_Range || kind == SPA_CHOICE_Step) && n >= 3) return values[2];
    for (uint32_t i = first_alternative(kind, n); i < n; i++) {
        if (values[i].denom == 0) continue;
        if (best.denom == 0 || (uint64_t)values[i].num * best.denom > (uint64_t)best.num * values[i].denom)
            best = values[i];
    }
    return best;
}

// Adds what one of a camera's formats offers to `modes`.
void dlc_modes_add(struct dlc_modes *modes, const struct spa_pod *param) {
    uint32_t media = 0, subtype = 0;
    if (spa_format_parse(param, &media, &subtype) < 0 || media != SPA_MEDIA_TYPE_video) return;
    const struct spa_pod_object *object = (const struct spa_pod_object *)param;
    const struct spa_pod_prop *prop;
    const struct spa_pod *format_pod = NULL, *size_pod = NULL, *rate_pod = NULL;
    SPA_POD_OBJECT_FOREACH(object, prop) {
        if (prop->key == SPA_FORMAT_VIDEO_format) format_pod = &prop->value;
        else if (prop->key == SPA_FORMAT_VIDEO_size) size_pod = &prop->value;
        else if (prop->key == SPA_FORMAT_VIDEO_framerate) rate_pod = &prop->value;
        else if (prop->key == SPA_FORMAT_VIDEO_modifier) return; // DMA-BUF tiling: not read here
    }
    if (size_pod == NULL) return;
    // A format without a rate runs at whatever the camera does, as one with
    // PipeWire's 0/1 for a variable rate; libcamera's nodes never state one.
    struct spa_fraction rate = rate_pod ? fastest(rate_pod) : SPA_FRACTION(0, 1);
    if (rate.denom == 0) return;

    uint32_t formats[64], n_formats = 0, n, kind;
    if (subtype == SPA_MEDIA_SUBTYPE_mjpg) {
        formats[n_formats++] = DLC_MJPG;
    } else if (format_pod) {
        const uint32_t *ids = choices(format_pod, SPA_TYPE_Id, &n, &kind);
        for (uint32_t i = first_alternative(kind, n); ids && i < n && n_formats < 64; i++) {
            uint32_t f = format_of(subtype, ids[i]);
            if (f) formats[n_formats++] = f;
        }
    }

    const struct spa_rectangle *sizes = choices(size_pod, SPA_TYPE_Rectangle, &n, &kind);
    if (sizes == NULL) return;
    struct spa_rectangle list[32];
    uint32_t n_list = 0;
    if (kind == SPA_CHOICE_None || kind == SPA_CHOICE_Enum) {
        for (uint32_t i = first_alternative(kind, n); i < n && n_list < 32; i++) list[n_list++] = sizes[i];
    } else if ((kind == SPA_CHOICE_Range || kind == SPA_CHOICE_Step) && n >= 3) {
        // A range: its largest size and the usual ones inside it, on its
        // step, off which PipeWire refuses them.
        static const struct spa_rectangle usual[] = {
            { 3840, 2160 }, { 2560, 1440 }, { 1920, 1080 }, { 1280, 960 }, { 1280, 720 },
            { 1024, 768 }, { 800, 600 }, { 640, 480 }, { 320, 240 },
        };
        struct spa_rectangle min = sizes[1], max = sizes[2], step = { 1, 1 };
        if (kind == SPA_CHOICE_Step && n >= 4 && sizes[3].width && sizes[3].height) step = sizes[3];
        list[n_list++] = max;
        for (size_t i = 0; i < SPA_N_ELEMENTS(usual); i++) {
            if (usual[i].width >= min.width && usual[i].width <= max.width &&
                usual[i].height >= min.height && usual[i].height <= max.height &&
                usual[i].width % step.width == 0 && usual[i].height % step.height == 0)
                list[n_list++] = usual[i];
        }
    }
    for (uint32_t f = 0; f < n_formats; f++)
        for (uint32_t i = 0; i < n_list; i++)
            add_mode(modes, formats[f], list[i].width, list[i].height, rate);
}

static char *copy(const char *text) {
    return text ? strdup(text) : NULL;
}

static void node_param(void *opaque, int seq, uint32_t id, uint32_t index, uint32_t next,
        const struct spa_pod *param) {
    (void)seq; (void)index; (void)next;
    struct dlc_node *node = opaque;
    if (id == SPA_PARAM_EnumFormat && param != NULL) dlc_modes_add(&node->modes, param);
}

// The registry leaves out which way a camera looks; its node says it, before
// its formats.
static void node_info(void *opaque, const struct pw_node_info *info) {
    struct dlc_node *node = opaque;
    if (!(info->change_mask & PW_NODE_CHANGE_MASK_PROPS) || info->props == NULL) return;
    free(node->location);
    node->location = copy(spa_dict_lookup(info->props, "api.libcamera.location"));
}

static const struct pw_node_events node_events = {
    PW_VERSION_NODE_EVENTS,
    .info = node_info,
    .param = node_param,
};

static void free_node(struct dlc_node *node) {
    spa_list_remove(&node->link);
    if (node->proxy) {
        spa_hook_remove(&node->listener);
        pw_proxy_destroy(node->proxy);
    }
    free(node->serial);
    free(node->name);
    free(node->description);
    free(node->location);
    free(node->modes.list);
    free(node);
}

static void registry_global(void *opaque, uint32_t id, uint32_t permissions, const char *type,
        uint32_t version, const struct spa_dict *props) {
    (void)permissions; (void)version;
    struct dlc_core *c = opaque;
    if (strcmp(type, PW_TYPE_INTERFACE_Node) != 0 || props == NULL) return;
    const char *class = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (class == NULL || strcmp(class, "Video/Source") != 0) return;
    const char *role = spa_dict_lookup(props, PW_KEY_MEDIA_ROLE);
    if (role != NULL && strcmp(role, "Camera") != 0) return;
    struct dlc_node *node;
    // The portal's remote announces a node again once its permissions are set.
    spa_list_for_each(node, &c->nodes, link) {
        if (node->id != id) continue;
        if (node->modes.count == 0) {
            // The first time it may not have let its formats be read.
            pw_node_enum_params((struct pw_node *)node->proxy, 0, SPA_PARAM_EnumFormat, 0, UINT32_MAX, NULL);
            c->pending = pw_core_sync(c->core, PW_ID_CORE, c->pending);
        }
        return;
    }
    node = calloc(1, sizeof(*node));
    if (node == NULL) return;
    node->id = id;
    node->serial = copy(spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL));
    node->name = copy(spa_dict_lookup(props, PW_KEY_NODE_NAME));
    node->description = copy(spa_dict_lookup(props, PW_KEY_NODE_DESCRIPTION));
    if (node->description == NULL) node->description = copy(spa_dict_lookup(props, PW_KEY_NODE_NICK));
    spa_list_append(&c->nodes, &node->link);
    node->proxy = pw_registry_bind(c->registry, id, PW_TYPE_INTERFACE_Node, PW_VERSION_NODE, 0);
    if (node->proxy == NULL) {
        free_node(node);
        return;
    }
    pw_proxy_add_object_listener(node->proxy, &node->listener, &node_events, node);
    pw_node_enum_params((struct pw_node *)node->proxy, 0, SPA_PARAM_EnumFormat, 0, UINT32_MAX, NULL);
    c->generation++;
    // Ask when the formats are in.
    c->pending = pw_core_sync(c->core, PW_ID_CORE, c->pending);
}

static void registry_global_remove(void *opaque, uint32_t id) {
    struct dlc_core *c = opaque;
    struct dlc_node *node, *t;
    spa_list_for_each_safe(node, t, &c->nodes, link) {
        if (node->id == id) {
            free_node(node);
            c->generation++;
        }
    }
    struct dlc_stream *s;
    spa_list_for_each(s, &c->streams, link) {
        if (s->target == id) {
            s->error = ENODEV;
            wake(s->eventfd);
        }
    }
}

static const struct pw_registry_events registry_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = registry_global,
    .global_remove = registry_global_remove,
};

static void core_done(void *opaque, uint32_t id, int seq) {
    struct dlc_core *c = opaque;
    if (id == PW_ID_CORE && seq == c->pending) {
        c->done = seq;
        c->generation++;
        pw_thread_loop_signal(c->loop, false);
    }
}

static void core_error(void *opaque, uint32_t id, int seq, int res, const char *message) {
    (void)seq;
    struct dlc_core *c = opaque;
    if (id != PW_ID_CORE) return;
    pw_log_warn("Droidloom cameras: PipeWire failed: %s (%s)", message ? message : "", spa_strerror(res));
    c->error = res == -EPIPE || res == 0 ? EPIPE : -res;
    struct dlc_stream *s;
    spa_list_for_each(s, &c->streams, link) {
        s->error = EPIPE;
        wake(s->eventfd);
    }
    pw_thread_loop_signal(c->loop, false);
}

static const struct pw_core_events core_events = {
    PW_VERSION_CORE_EVENTS,
    .done = core_done,
    .error = core_error,
};

void dlc_core_close(struct dlc_core *c);

// Connects over the portal's remote `fd`, which this call takes, and waits
// until the cameras and their formats are known.
struct dlc_core *dlc_core_open(int fd, int *error) {
    pw_init(NULL, NULL);
    struct dlc_core *c = calloc(1, sizeof(*c));
    if (c == NULL) {
        close(fd);
        *error = ENOMEM;
        return NULL;
    }
    spa_list_init(&c->nodes);
    spa_list_init(&c->streams);
    c->loop = pw_thread_loop_new("droidloom-cameras", NULL);
    if (c->loop == NULL) goto fail_fd;
    c->context = pw_context_new(pw_thread_loop_get_loop(c->loop), NULL, 0);
    if (c->context == NULL) goto fail_fd;
    if (pw_thread_loop_start(c->loop) < 0) goto fail_fd;
    pw_thread_loop_lock(c->loop);
    c->core = pw_context_connect_fd(c->context, fd, NULL, 0);
    if (c->core == NULL) {
        *error = errno ? errno : EIO;
        pw_thread_loop_unlock(c->loop);
        dlc_core_close(c);
        return NULL;
    }
    pw_core_add_listener(c->core, &c->core_listener, &core_events, c);
    c->registry = pw_core_get_registry(c->core, PW_VERSION_REGISTRY, 0);
    pw_registry_add_listener(c->registry, &c->registry_listener, &registry_events, c);
    // Every camera found binds its node and syncs again, so once the last
    // sync is answered the cameras and their formats are in.
    c->pending = pw_core_sync(c->core, PW_ID_CORE, 0);
    while (c->done != c->pending && c->error == 0) {
        if (pw_thread_loop_timed_wait(c->loop, 3) != 0) {
            c->error = ETIMEDOUT;
            break;
        }
    }
    int failed = c->error;
    pw_thread_loop_unlock(c->loop);
    if (failed) {
        *error = failed;
        dlc_core_close(c);
        return NULL;
    }
    return c;

fail_fd:
    close(fd);
    *error = errno ? errno : ENOMEM;
    dlc_core_close(c);
    return NULL;
}

void dlc_core_close(struct dlc_core *c) {
    if (c == NULL) return;
    if (c->loop) pw_thread_loop_stop(c->loop);
    struct dlc_node *node, *t;
    spa_list_for_each_safe(node, t, &c->nodes, link) free_node(node);
    if (c->registry) {
        spa_hook_remove(&c->registry_listener);
        pw_proxy_destroy((struct pw_proxy *)c->registry);
    }
    if (c->core) {
        spa_hook_remove(&c->core_listener);
        pw_core_disconnect(c->core);
    }
    if (c->context) pw_context_destroy(c->context);
    if (c->loop) pw_thread_loop_destroy(c->loop);
    free(c);
}

// Rust reads the cameras between lock and unlock.
void dlc_core_lock(struct dlc_core *c) { pw_thread_loop_lock(c->loop); }
void dlc_core_unlock(struct dlc_core *c) { pw_thread_loop_unlock(c->loop); }
int dlc_core_error(const struct dlc_core *c) { return c->error; }
uint64_t dlc_core_generation(const struct dlc_core *c) { return c->generation; }

struct dlc_node_info {
    uint32_t id;
    const char *name, *description, *location;
    const struct dlc_mode *modes;
    size_t n_modes;
};

size_t dlc_core_nodes(struct dlc_core *c, struct dlc_node_info *out, size_t max) {
    size_t n = 0;
    struct dlc_node *node;
    spa_list_for_each(node, &c->nodes, link) {
        if (n == max) break;
        out[n++] = (struct dlc_node_info){
            node->id, node->name, node->description, node->location,
            node->modes.list, node->modes.count,
        };
    }
    return n;
}

static struct dlc_mapping *mapping_of(struct dlc_stream *s, struct pw_buffer *buffer) {
    for (int i = 0; i < MAX_BUFFERS; i++)
        if (s->mappings[i].buffer == buffer) return &s->mappings[i];
    return NULL;
}

static void stream_state(void *opaque, enum pw_stream_state old, enum pw_stream_state state,
        const char *error) {
    (void)old;
    struct dlc_stream *s = opaque;
    if (state == PW_STREAM_STATE_ERROR || state == PW_STREAM_STATE_UNCONNECTED) {
        if (error) pw_log_warn("Droidloom camera stream: %s", error);
        s->error = state == PW_STREAM_STATE_ERROR ? EIO : ENODEV;
        wake(s->eventfd);
    }
}

static void stream_param(void *opaque, uint32_t id, const struct spa_pod *param) {
    struct dlc_stream *s = opaque;
    if (id != SPA_PARAM_Format || param == NULL) return;
    uint32_t media = 0, subtype = 0;
    if (spa_format_parse(param, &media, &subtype) < 0 || media != SPA_MEDIA_TYPE_video) {
        s->error = ENOTSUP;
        wake(s->eventfd);
        return;
    }
    uint32_t format = 0, width = 0, height = 0;
    if (subtype == SPA_MEDIA_SUBTYPE_raw) {
        struct spa_video_info_raw raw = { 0 };
        if (spa_format_video_raw_parse(param, &raw) < 0) return;
        format = format_of(subtype, raw.format);
        width = raw.size.width;
        height = raw.size.height;
    } else if (subtype == SPA_MEDIA_SUBTYPE_mjpg) {
        struct spa_video_info_mjpg mjpg = { 0 };
        if (spa_format_video_mjpg_parse(param, &mjpg) < 0) return;
        format = DLC_MJPG;
        width = mjpg.size.width;
        height = mjpg.size.height;
    }
    if (format != s->format || width != s->width || height != s->height) {
        // Something other than what was asked: the broker said this size.
        s->error = ENOTSUP;
        wake(s->eventfd);
        return;
    }
    uint8_t storage[256];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *params[] = {
        spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
            // One with the broker, one coming back, one free for the camera.
            SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 3, 16),
            SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(
                (1 << SPA_DATA_MemPtr) | (1 << SPA_DATA_MemFd) | (1 << SPA_DATA_DmaBuf))),
    };
    pw_stream_update_params(s->stream, params, 1);
}

static void stream_add_buffer(void *opaque, struct pw_buffer *buffer) {
    struct dlc_stream *s = opaque;
    struct dlc_mapping *free_slot = mapping_of(s, NULL);
    if (free_slot == NULL || buffer->buffer->n_datas == 0) return;
    struct spa_data *d = &buffer->buffer->datas[0];
    // PipeWire maps memfds; a DMA-BUF it left unmapped is mapped here.
    if (d->data == NULL && d->type == SPA_DATA_DmaBuf && d->fd >= 0) {
        size_t size = d->mapoffset + d->maxsize;
        void *data = mmap(NULL, size, PROT_READ, MAP_SHARED, d->fd, 0);
        if (data == MAP_FAILED) return;
        *free_slot = (struct dlc_mapping){ buffer, data, size };
    } else {
        *free_slot = (struct dlc_mapping){ buffer, NULL, 0 };
    }
}

static void stream_remove_buffer(void *opaque, struct pw_buffer *buffer) {
    struct dlc_stream *s = opaque;
    if (s->newest == buffer) s->newest = NULL;
    struct dlc_mapping *m = mapping_of(s, buffer);
    if (m == NULL) return;
    if (m->data) munmap(m->data, m->size);
    *m = (struct dlc_mapping){ 0 };
}

static void stream_process(void *opaque) {
    struct dlc_stream *s = opaque;
    struct pw_buffer *buffer;
    bool fresh = false;
    // Only the newest frame is kept; older ones go straight back.
    while ((buffer = pw_stream_dequeue_buffer(s->stream)) != NULL) {
        if (s->newest) pw_stream_queue_buffer(s->stream, s->newest);
        s->newest = buffer;
        fresh = true;
    }
    if (fresh) wake(s->eventfd);
}

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = stream_state,
    .param_changed = stream_param,
    .add_buffer = stream_add_buffer,
    .remove_buffer = stream_remove_buffer,
    .process = stream_process,
};

void dlc_stream_close(struct dlc_stream *s);

// Streams camera `id` in exactly this mode; `eventfd` is told of every new
// frame and of the stream's end.
struct dlc_stream *dlc_stream_open(struct dlc_core *c, uint32_t id, const struct dlc_mode *mode,
        int eventfd, int *error) {
    struct dlc_stream *s = calloc(1, sizeof(*s));
    if (s == NULL) {
        *error = ENOMEM;
        return NULL;
    }
    s->core = c;
    s->target = id;
    s->format = mode->format;
    s->width = mode->width;
    s->height = mode->height;
    s->eventfd = eventfd;
    pw_thread_loop_lock(c->loop);
    spa_list_append(&c->streams, &s->link);
    const char *target = NULL;
    struct dlc_node *node;
    spa_list_for_each(node, &c->nodes, link) {
        if (node->id == id) target = node->serial ? node->serial : node->name;
    }
    if (target == NULL) {
        *error = ENODEV;
        pw_thread_loop_unlock(c->loop);
        dlc_stream_close(s);
        return NULL;
    }
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Camera",
        PW_KEY_APP_NAME, "Droidloom",
        PW_KEY_NODE_NAME, "droidloom-camera",
        PW_KEY_NODE_DESCRIPTION, "Droidloom camera",
        PW_KEY_TARGET_OBJECT, target,
        PW_KEY_NODE_DONT_RECONNECT, "true",
        NULL);
    s->stream = pw_stream_new(c->core, "droidloom-camera", props);
    if (s->stream == NULL) {
        *error = errno ? errno : ENOMEM;
        pw_thread_loop_unlock(c->loop);
        dlc_stream_close(s);
        return NULL;
    }
    pw_stream_add_listener(s->stream, &s->listener, &stream_events, s);

    uint8_t storage[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    struct spa_rectangle size = SPA_RECTANGLE(mode->width, mode->height);
    // Without a stated rate, the most Android's streams run at.
    struct spa_fraction rate = mode->fps_num ? SPA_FRACTION(mode->fps_num, mode->fps_den)
                                             : SPA_FRACTION(30, 1);
    struct spa_fraction slowest = SPA_FRACTION(0, 1);
    const struct spa_pod *params[1];
    if (mode->format == DLC_MJPG) {
        params[0] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
            SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
            SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_mjpg),
            SPA_FORMAT_VIDEO_size, SPA_POD_Rectangle(&size),
            SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&rate, &slowest, &rate));
    } else {
        params[0] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
            SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
            SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
            SPA_FORMAT_VIDEO_format, SPA_POD_Id(video_of(mode->format)),
            SPA_FORMAT_VIDEO_size, SPA_POD_Rectangle(&size),
            SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&rate, &slowest, &rate));
    }
    int result = pw_stream_connect(s->stream, PW_DIRECTION_INPUT, PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, params, 1);
    pw_thread_loop_unlock(c->loop);
    if (result < 0) {
        *error = -result;
        dlc_stream_close(s);
        return NULL;
    }
    return s;
}

void dlc_stream_close(struct dlc_stream *s) {
    if (s == NULL) return;
    struct dlc_core *c = s->core;
    pw_thread_loop_lock(c->loop);
    if (s->stream) {
        spa_hook_remove(&s->listener);
        pw_stream_destroy(s->stream);
    }
    for (int i = 0; i < MAX_BUFFERS; i++)
        if (s->mappings[i].data) munmap(s->mappings[i].data, s->mappings[i].size);
    spa_list_remove(&s->link);
    pw_thread_loop_unlock(c->loop);
    free(s);
}

static void dma_buf_sync(const struct spa_data *d, uint64_t flags) {
    if (d->type != SPA_DATA_DmaBuf || d->fd < 0) return;
    struct dma_buf_sync sync = { flags };
    while (ioctl(d->fd, DMA_BUF_IOCTL_SYNC, &sync) < 0 && (errno == EINTR || errno == EAGAIN));
}

// The stream's error, 0 while it runs.
int dlc_stream_error(struct dlc_stream *s) {
    pw_thread_loop_lock(s->core->loop);
    int error = s->error;
    pw_thread_loop_unlock(s->core->loop);
    return error;
}

// Takes the newest frame and returns 1 with the loop locked, so PipeWire
// neither reuses nor frees it while Rust reads it in place; then
// dlc_stream_done gives it back and unlocks. 0 when there is none.
int dlc_stream_frame(struct dlc_stream *s, struct dlc_frame *frame) {
    pw_thread_loop_lock(s->core->loop);
    struct pw_buffer *buffer = s->newest;
    if (buffer == NULL || s->error) {
        pw_thread_loop_unlock(s->core->loop);
        return 0;
    }
    struct spa_buffer *b = buffer->buffer;
    struct dlc_mapping *m = mapping_of(s, buffer);
    *frame = (struct dlc_frame){ .format = s->format, .width = s->width, .height = s->height };
    for (uint32_t i = 0; i < b->n_datas && i < 4; i++) {
        struct spa_data *d = &b->datas[i];
        const uint8_t *base = d->data;
        if (base == NULL && i == 0 && m && m->data) base = (const uint8_t *)m->data + d->mapoffset;
        if (base == NULL || d->chunk == NULL) break;
        uint32_t offset = d->chunk->offset % SPA_MAX(d->maxsize, 1u);
        uint32_t size = SPA_MIN(d->chunk->size, d->maxsize - offset);
        if (d->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED) size = 0;
        dma_buf_sync(d, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
        frame->plane[i] = (struct dlc_plane){ base + offset, size, d->chunk->stride };
        frame->planes++;
    }
    if (frame->planes == 0) {
        s->newest = NULL;
        pw_stream_queue_buffer(s->stream, buffer);
        pw_thread_loop_unlock(s->core->loop);
        return 0;
    }
    return 1;
}

void dlc_stream_done(struct dlc_stream *s) {
    struct pw_buffer *buffer = s->newest;
    if (buffer) {
        for (uint32_t i = 0; i < buffer->buffer->n_datas && i < 4; i++)
            dma_buf_sync(&buffer->buffer->datas[i], DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        s->newest = NULL;
        pw_stream_queue_buffer(s->stream, buffer);
    }
    pw_thread_loop_unlock(s->core->loop);
}
