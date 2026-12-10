/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomV4l2C2"

#include "V4l2Device.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#include <algorithm>
#include <cstring>

#include <log/log.h>

namespace droidloom::v4l2c2 {

V4l2Device::~V4l2Device() {
    close();
}

bool V4l2Device::open(const char* path) {
    close();
    mFd = ::open(path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (mFd < 0) {
        ALOGW("Failed to open %s: %s", path, strerror(errno));
        return false;
    }
    return true;
}

void V4l2Device::close() {
    if (mFd >= 0) {
        ::close(mFd);
        mFd = -1;
    }
}

int V4l2Device::ioctlRetry(unsigned long request, void* arg) const {
    if (mFd < 0) {
        errno = EBADF;
        return -1;
    }
    int rc;
    do {
        rc = ::ioctl(mFd, request, arg);
    } while (rc < 0 && errno == EINTR);
    return rc;
}

std::vector<uint32_t> V4l2Device::enumFormats(uint32_t bufType) const {
    std::vector<uint32_t> formats;
    for (uint32_t i = 0; i < 32; ++i) {
        v4l2_fmtdesc desc = {};
        desc.index = i;
        desc.type = bufType;
        if (ioctlRetry(VIDIOC_ENUM_FMT, &desc) != 0) {
            break;
        }
        formats.push_back(desc.pixelformat);
    }
    return formats;
}

bool V4l2Device::supportsFormat(uint32_t bufType, uint32_t fourcc) const {
    auto fmts = enumFormats(bufType);
    return std::find(fmts.begin(), fmts.end(), fourcc) != fmts.end();
}

bool V4l2Device::setFormat(uint32_t bufType, uint32_t pixelFormat, uint32_t width, uint32_t height,
                           uint32_t sizeImage, PlaneLayout* outLayout) {
    v4l2_format fmt = {};
    fmt.type = bufType;
    fmt.fmt.pix_mp.pixelformat = pixelFormat;
    fmt.fmt.pix_mp.width = width;
    fmt.fmt.pix_mp.height = height;
    fmt.fmt.pix_mp.field = V4L2_FIELD_NONE;
    fmt.fmt.pix_mp.num_planes = 1;
    fmt.fmt.pix_mp.plane_fmt[0].sizeimage = sizeImage;
    if (ioctlRetry(VIDIOC_S_FMT, &fmt) != 0) {
        ALOGE("VIDIOC_S_FMT(type=%u, fmt=0x%x, %ux%u) failed: %s",
              bufType, pixelFormat, width, height, strerror(errno));
        return false;
    }
    if (outLayout) {
        outLayout->pixelFormat = fmt.fmt.pix_mp.pixelformat;
        outLayout->width = fmt.fmt.pix_mp.width;
        outLayout->height = fmt.fmt.pix_mp.height;
        outLayout->bytesPerLine = fmt.fmt.pix_mp.plane_fmt[0].bytesperline;
        outLayout->sizeImage = fmt.fmt.pix_mp.plane_fmt[0].sizeimage;
        outLayout->cropLeft = 0;
        outLayout->cropTop = 0;
        outLayout->cropWidth = width;
        outLayout->cropHeight = height;
    }
    return true;
}

bool V4l2Device::getFormat(uint32_t bufType, PlaneLayout* outLayout) const {
    v4l2_format fmt = {};
    fmt.type = bufType;
    if (ioctlRetry(VIDIOC_G_FMT, &fmt) != 0) {
        ALOGE("VIDIOC_G_FMT(type=%u) failed: %s", bufType, strerror(errno));
        return false;
    }
    if (outLayout) {
        outLayout->pixelFormat = fmt.fmt.pix_mp.pixelformat;
        outLayout->width = fmt.fmt.pix_mp.width;
        outLayout->height = fmt.fmt.pix_mp.height;
        outLayout->bytesPerLine = fmt.fmt.pix_mp.plane_fmt[0].bytesperline;
        outLayout->sizeImage = fmt.fmt.pix_mp.plane_fmt[0].sizeimage;
        outLayout->cropLeft = 0;
        outLayout->cropTop = 0;
        outLayout->cropWidth = fmt.fmt.pix_mp.width;
        outLayout->cropHeight = fmt.fmt.pix_mp.height;
    }
    return true;
}

bool V4l2Device::getSelection(uint32_t bufType, uint32_t target, v4l2_rect* outRect) const {
    v4l2_selection sel = {};
    sel.type = bufType;
    sel.target = target;
    if (ioctlRetry(VIDIOC_G_SELECTION, &sel) != 0) {
        return false;
    }
    if (outRect) {
        *outRect = sel.r;
    }
    return true;
}

bool V4l2Device::setSelection(uint32_t bufType, uint32_t target, const v4l2_rect& rect) {
    v4l2_selection sel = {};
    sel.type = bufType;
    sel.target = target;
    sel.r = rect;
    if (ioctlRetry(VIDIOC_S_SELECTION, &sel) != 0) {
        ALOGW("VIDIOC_S_SELECTION(type=%u, target=%u, %ux%u) failed: %s",
              bufType, target, rect.width, rect.height, strerror(errno));
        return false;
    }
    return true;
}

bool V4l2Device::setControl(uint32_t id, int32_t value) {
    v4l2_control ctrl = {};
    ctrl.id = id;
    ctrl.value = value;
    if (ioctlRetry(VIDIOC_S_CTRL, &ctrl) != 0) {
        ALOGV("VIDIOC_S_CTRL(id=0x%x, val=%d) failed: %s", id, value, strerror(errno));
        return false;
    }
    return true;
}

bool V4l2Device::getControl(uint32_t id, int32_t* outValue) const {
    v4l2_control ctrl = {};
    ctrl.id = id;
    if (ioctlRetry(VIDIOC_G_CTRL, &ctrl) != 0) {
        return false;
    }
    if (outValue) {
        *outValue = ctrl.value;
    }
    return true;
}

bool V4l2Device::setFrameRate(uint32_t bufType, uint32_t fps) {
    if (fps == 0) {
        fps = 30;
    }
    v4l2_streamparm parm = {};
    parm.type = bufType;
    if (bufType == V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE) {
        parm.parm.output.timeperframe.numerator = 1;
        parm.parm.output.timeperframe.denominator = fps;
    } else {
        parm.parm.capture.timeperframe.numerator = 1;
        parm.parm.capture.timeperframe.denominator = fps;
    }
    return ioctlRetry(VIDIOC_S_PARM, &parm) == 0;
}

bool V4l2Device::subscribeEvent(uint32_t eventType) {
    v4l2_event_subscription sub = {};
    sub.type = eventType;
    return ioctlRetry(VIDIOC_SUBSCRIBE_EVENT, &sub) == 0;
}

bool V4l2Device::dequeueEvent(v4l2_event* outEvent) {
    v4l2_event ev = {};
    if (ioctlRetry(VIDIOC_DQEVENT, &ev) != 0) {
        return false;
    }
    if (outEvent) {
        *outEvent = ev;
    }
    return true;
}

bool V4l2Device::reqBufsMmap(uint32_t bufType, uint32_t count,
                             std::vector<MmapBuffer>* outBuffers) {
    releaseBufsMmap(bufType, outBuffers);

    v4l2_requestbuffers req = {};
    req.count = count;
    req.type = bufType;
    req.memory = V4L2_MEMORY_MMAP;
    if (ioctlRetry(VIDIOC_REQBUFS, &req) != 0 || req.count == 0) {
        ALOGE("VIDIOC_REQBUFS(type=%u, count=%u) failed: %s (got %u)",
              bufType, count, strerror(errno), req.count);
        return false;
    }

    outBuffers->reserve(req.count);
    for (uint32_t i = 0; i < req.count; ++i) {
        v4l2_buffer buf = {};
        v4l2_plane planes[1] = {};
        buf.type = bufType;
        buf.memory = V4L2_MEMORY_MMAP;
        buf.index = i;
        buf.length = 1;
        buf.m.planes = planes;
        if (ioctlRetry(VIDIOC_QUERYBUF, &buf) != 0) {
            ALOGE("VIDIOC_QUERYBUF(type=%u, idx=%u) failed: %s", bufType, i, strerror(errno));
            releaseBufsMmap(bufType, outBuffers);
            return false;
        }
        void* addr = ::mmap(nullptr, planes[0].length, PROT_READ | PROT_WRITE, MAP_SHARED,
                            mFd, planes[0].m.mem_offset);
        if (addr == MAP_FAILED) {
            ALOGE("mmap(type=%u, idx=%u, len=%u) failed: %s",
                  bufType, i, planes[0].length, strerror(errno));
            releaseBufsMmap(bufType, outBuffers);
            return false;
        }
        MmapBuffer mb;
        mb.index = i;
        mb.addr = addr;
        mb.length = planes[0].length;
        mb.queued = false;
        outBuffers->push_back(mb);
    }
    return true;
}

void V4l2Device::releaseBufsMmap(uint32_t bufType, std::vector<MmapBuffer>* buffers) {
    if (!buffers) {
        return;
    }
    for (auto& mb : *buffers) {
        if (mb.addr && mb.addr != MAP_FAILED) {
            ::munmap(mb.addr, mb.length);
            mb.addr = nullptr;
        }
    }
    buffers->clear();

    if (mFd >= 0) {
        v4l2_requestbuffers req = {};
        req.count = 0;
        req.type = bufType;
        req.memory = V4L2_MEMORY_MMAP;
        ioctlRetry(VIDIOC_REQBUFS, &req);
    }
}

bool V4l2Device::qbuf(uint32_t bufType, uint32_t index, uint32_t bytesUsed,
                      uint64_t timestampUs, uint32_t flags) {
    v4l2_buffer buf = {};
    v4l2_plane planes[1] = {};
    buf.type = bufType;
    buf.memory = V4L2_MEMORY_MMAP;
    buf.index = index;
    buf.length = 1;
    buf.m.planes = planes;
    buf.flags = flags;
    buf.timestamp.tv_sec = static_cast<time_t>(timestampUs / 1000000ULL);
    buf.timestamp.tv_usec = static_cast<suseconds_t>(timestampUs % 1000000ULL);
    planes[0].bytesused = bytesUsed;
    planes[0].data_offset = 0;
    if (ioctlRetry(VIDIOC_QBUF, &buf) != 0) {
        ALOGE("VIDIOC_QBUF(type=%u, idx=%u, bytes=%u) failed: %s",
              bufType, index, bytesUsed, strerror(errno));
        return false;
    }
    return true;
}

int V4l2Device::dqbuf(uint32_t bufType, DequeuedBuffer* out) {
    v4l2_buffer buf = {};
    v4l2_plane planes[1] = {};
    buf.type = bufType;
    buf.memory = V4L2_MEMORY_MMAP;
    buf.length = 1;
    buf.m.planes = planes;
    if (ioctlRetry(VIDIOC_DQBUF, &buf) != 0) {
        if (errno == EAGAIN) {
            return 0;
        }
        if (errno == EPIPE) {
            return -1;
        }
        ALOGE("VIDIOC_DQBUF(type=%u) failed: %s", bufType, strerror(errno));
        return -2;
    }
    if (out) {
        out->index = buf.index;
        out->bytesUsed = planes[0].bytesused;
        out->dataOffset = planes[0].data_offset;
        out->flags = buf.flags;
        out->timestampUs = static_cast<uint64_t>(buf.timestamp.tv_sec) * 1000000ULL +
                           static_cast<uint64_t>(buf.timestamp.tv_usec);
    }
    return 1;
}

bool V4l2Device::streamOn(uint32_t bufType) {
    uint32_t type = bufType;
    if (ioctlRetry(VIDIOC_STREAMON, &type) != 0) {
        ALOGE("VIDIOC_STREAMON(type=%u) failed: %s", bufType, strerror(errno));
        return false;
    }
    return true;
}

bool V4l2Device::streamOff(uint32_t bufType) {
    uint32_t type = bufType;
    return ioctlRetry(VIDIOC_STREAMOFF, &type) == 0;
}

bool V4l2Device::decCmd(uint32_t cmd) {
    v4l2_decoder_cmd dcmd = {};
    dcmd.cmd = cmd;
    return ioctlRetry(VIDIOC_DECODER_CMD, &dcmd) == 0;
}

bool V4l2Device::encCmd(uint32_t cmd) {
    v4l2_encoder_cmd ecmd = {};
    ecmd.cmd = cmd;
    return ioctlRetry(VIDIOC_ENCODER_CMD, &ecmd) == 0;
}

int V4l2Device::pollEvents(short events, int timeoutMs) {
    if (mFd < 0) {
        return -1;
    }
    pollfd pfd = {};
    pfd.fd = mFd;
    pfd.events = events;
    int rc;
    do {
        rc = ::poll(&pfd, 1, timeoutMs);
    } while (rc < 0 && errno == EINTR);
    if (rc < 0) {
        return -1;
    }
    if (rc == 0) {
        return 0;
    }
    return pfd.revents;
}

std::vector<uint32_t> probeDeviceFormats(const char* path, uint32_t bufType) {
    V4l2Device dev;
    if (!dev.open(path)) {
        return {};
    }
    return dev.enumFormats(bufType);
}

bool copyNv12ToGraphicView(const uint8_t* src, const PlaneLayout& layout, C2GraphicView* dst) {
    if (!src || !dst || dst->error() != C2_OK) {
        return false;
    }
    const C2PlanarLayout pl = dst->layout();
    if (pl.type != C2PlanarLayout::TYPE_YUV || pl.numPlanes < 3) {
        ALOGE("Unexpected output graphic layout type=%u planes=%u", pl.type, pl.numPlanes);
        return false;
    }

    const uint32_t w = std::min(layout.cropWidth, dst->width());
    const uint32_t h = std::min(layout.cropHeight, dst->height());
    const uint32_t srcStride = layout.bytesPerLine ? layout.bytesPerLine : layout.width;
    const uint32_t srcScanlines = layout.height;
    const uint8_t* srcY = src + static_cast<size_t>(layout.cropTop) * srcStride + layout.cropLeft;
    const uint8_t* srcUV = src + static_cast<size_t>(srcScanlines) * srcStride +
                           static_cast<size_t>(layout.cropTop / 2) * srcStride +
                           (layout.cropLeft & ~1u);

    uint8_t* dstY = dst->data()[C2PlanarLayout::PLANE_Y];
    uint8_t* dstU = dst->data()[C2PlanarLayout::PLANE_U];
    uint8_t* dstV = dst->data()[C2PlanarLayout::PLANE_V];
    const int32_t dstYRow = pl.planes[C2PlanarLayout::PLANE_Y].rowInc;
    const int32_t dstURow = pl.planes[C2PlanarLayout::PLANE_U].rowInc;
    const int32_t dstVRow = pl.planes[C2PlanarLayout::PLANE_V].rowInc;
    const int32_t dstUCol = pl.planes[C2PlanarLayout::PLANE_U].colInc;
    const int32_t dstVCol = pl.planes[C2PlanarLayout::PLANE_V].colInc;

    for (uint32_t y = 0; y < h; ++y) {
        std::memcpy(dstY + y * dstYRow, srcY + y * srcStride, w);
    }

    const uint32_t cw = (w + 1) / 2;
    const uint32_t ch = (h + 1) / 2;
    if (dstUCol == 2 && dstVCol == 2 && dstV == dstU + 1 && dstURow == dstVRow) {
        // Direct NV12 copy
        for (uint32_t y = 0; y < ch; ++y) {
            std::memcpy(dstU + y * dstURow, srcUV + y * srcStride, cw * 2);
        }
    } else if (dstUCol == 2 && dstVCol == 2 && dstU == dstV + 1 && dstURow == dstVRow) {
        // NV12 -> NV21
        for (uint32_t y = 0; y < ch; ++y) {
            const uint8_t* s = srcUV + y * srcStride;
            uint8_t* d = dstV + y * dstVRow;
            for (uint32_t x = 0; x < cw; ++x) {
                d[2 * x] = s[2 * x + 1];
                d[2 * x + 1] = s[2 * x];
            }
        }
    } else if (dstUCol == 1 && dstVCol == 1) {
        // NV12 -> planar YV12 / I420
        for (uint32_t y = 0; y < ch; ++y) {
            const uint8_t* s = srcUV + y * srcStride;
            uint8_t* du = dstU + y * dstURow;
            uint8_t* dv = dstV + y * dstVRow;
            for (uint32_t x = 0; x < cw; ++x) {
                du[x] = s[2 * x];
                dv[x] = s[2 * x + 1];
            }
        }
    } else {
        for (uint32_t y = 0; y < ch; ++y) {
            const uint8_t* s = srcUV + y * srcStride;
            uint8_t* du = dstU + y * dstURow;
            uint8_t* dv = dstV + y * dstVRow;
            for (uint32_t x = 0; x < cw; ++x) {
                du[x * dstUCol] = s[2 * x];
                dv[x * dstVCol] = s[2 * x + 1];
            }
        }
    }
    return true;
}

bool copyP010ToGraphicView(const uint8_t* src, const PlaneLayout& layout, C2GraphicView* dst) {
    if (!src || !dst || dst->error() != C2_OK) {
        return false;
    }
    const C2PlanarLayout pl = dst->layout();
    if (pl.type != C2PlanarLayout::TYPE_YUV || pl.numPlanes < 3) {
        return false;
    }

    const uint32_t w = std::min(layout.cropWidth, dst->width());
    const uint32_t h = std::min(layout.cropHeight, dst->height());
    const uint32_t srcStride = layout.bytesPerLine ? layout.bytesPerLine : layout.width * 2;
    const uint32_t srcScanlines = layout.height;
    const uint8_t* srcY = src + static_cast<size_t>(layout.cropTop) * srcStride + layout.cropLeft * 2;
    const uint8_t* srcUV = src + static_cast<size_t>(srcScanlines) * srcStride +
                           static_cast<size_t>(layout.cropTop / 2) * srcStride +
                           (layout.cropLeft & ~1u) * 2;

    uint8_t* dstY = dst->data()[C2PlanarLayout::PLANE_Y];
    uint8_t* dstU = dst->data()[C2PlanarLayout::PLANE_U];
    uint8_t* dstV = dst->data()[C2PlanarLayout::PLANE_V];
    const int32_t dstYRow = pl.planes[C2PlanarLayout::PLANE_Y].rowInc;
    const int32_t dstURow = pl.planes[C2PlanarLayout::PLANE_U].rowInc;
    const int32_t dstVRow = pl.planes[C2PlanarLayout::PLANE_V].rowInc;
    const int32_t dstYCol = pl.planes[C2PlanarLayout::PLANE_Y].colInc;
    const int32_t dstUCol = pl.planes[C2PlanarLayout::PLANE_U].colInc;
    const int32_t dstVCol = pl.planes[C2PlanarLayout::PLANE_V].colInc;

    if (dstYCol == 2 && dstUCol == 4 && dstVCol == 4 && dstV == dstU + 2) {
        // Direct P010 -> P010 copy
        for (uint32_t y = 0; y < h; ++y) {
            std::memcpy(dstY + y * dstYRow, srcY + y * srcStride, w * 2);
        }
        const uint32_t ch = (h + 1) / 2;
        const uint32_t cw = (w + 1) / 2;
        for (uint32_t y = 0; y < ch; ++y) {
            std::memcpy(dstU + y * dstURow, srcUV + y * srcStride, cw * 4);
        }
        return true;
    }

    // Fallback: downconvert 10-bit P010 to 8-bit YUV420 (take top 8 bits of 16-bit LE samples)
    for (uint32_t y = 0; y < h; ++y) {
        const uint16_t* sy = reinterpret_cast<const uint16_t*>(srcY + y * srcStride);
        uint8_t* dy = dstY + y * dstYRow;
        for (uint32_t x = 0; x < w; ++x) {
            dy[x] = static_cast<uint8_t>(sy[x] >> 8);
        }
    }
    const uint32_t ch = (h + 1) / 2;
    const uint32_t cw = (w + 1) / 2;
    for (uint32_t y = 0; y < ch; ++y) {
        const uint16_t* suv = reinterpret_cast<const uint16_t*>(srcUV + y * srcStride);
        uint8_t* du = dstU + y * dstURow;
        uint8_t* dv = dstV + y * dstVRow;
        for (uint32_t x = 0; x < cw; ++x) {
            du[x * dstUCol] = static_cast<uint8_t>(suv[2 * x] >> 8);
            dv[x * dstVCol] = static_cast<uint8_t>(suv[2 * x + 1] >> 8);
        }
    }
    return true;
}

static inline uint8_t clampU8(int32_t v) {
    return static_cast<uint8_t>(v < 0 ? 0 : (v > 255 ? 255 : v));
}

bool convertGraphicViewToNv12(const C2GraphicView& src, uint32_t width, uint32_t height,
                              C2Color::matrix_t matrix, C2Color::range_t range,
                              uint8_t* dst, const PlaneLayout& layout) {
    if (src.error() != C2_OK || !dst) {
        return false;
    }
    const uint32_t w = std::min(width, src.width());
    const uint32_t h = std::min(height, src.height());
    const uint32_t dstStride = layout.bytesPerLine ? layout.bytesPerLine : layout.width;
    const uint32_t dstScanlines = layout.height;
    uint8_t* dstY = dst;
    uint8_t* dstUV = dst + static_cast<size_t>(dstScanlines) * dstStride;

    const C2PlanarLayout pl = src.layout();
    if (pl.type == C2PlanarLayout::TYPE_YUV && pl.numPlanes >= 3) {
        const uint8_t* srcY = src.data()[C2PlanarLayout::PLANE_Y];
        const uint8_t* srcU = src.data()[C2PlanarLayout::PLANE_U];
        const uint8_t* srcV = src.data()[C2PlanarLayout::PLANE_V];
        const int32_t srcYRow = pl.planes[C2PlanarLayout::PLANE_Y].rowInc;
        const int32_t srcURow = pl.planes[C2PlanarLayout::PLANE_U].rowInc;
        const int32_t srcVRow = pl.planes[C2PlanarLayout::PLANE_V].rowInc;
        const int32_t srcUCol = pl.planes[C2PlanarLayout::PLANE_U].colInc;
        const int32_t srcVCol = pl.planes[C2PlanarLayout::PLANE_V].colInc;

        for (uint32_t y = 0; y < h; ++y) {
            std::memcpy(dstY + y * dstStride, srcY + y * srcYRow, w);
        }
        const uint32_t cw = (w + 1) / 2;
        const uint32_t ch = (h + 1) / 2;
        if (srcUCol == 2 && srcVCol == 2 && srcV == srcU + 1 && srcURow == srcVRow) {
            for (uint32_t y = 0; y < ch; ++y) {
                std::memcpy(dstUV + y * dstStride, srcU + y * srcURow, cw * 2);
            }
        } else if (srcUCol == 2 && srcVCol == 2 && srcU == srcV + 1 && srcURow == srcVRow) {
            for (uint32_t y = 0; y < ch; ++y) {
                const uint8_t* s = srcV + y * srcVRow;
                uint8_t* d = dstUV + y * dstStride;
                for (uint32_t x = 0; x < cw; ++x) {
                    d[2 * x] = s[2 * x + 1];
                    d[2 * x + 1] = s[2 * x];
                }
            }
        } else if (srcUCol == 1 && srcVCol == 1) {
            for (uint32_t y = 0; y < ch; ++y) {
                const uint8_t* su = srcU + y * srcURow;
                const uint8_t* sv = srcV + y * srcVRow;
                uint8_t* d = dstUV + y * dstStride;
                for (uint32_t x = 0; x < cw; ++x) {
                    d[2 * x] = su[x];
                    d[2 * x + 1] = sv[x];
                }
            }
        } else {
            for (uint32_t y = 0; y < ch; ++y) {
                const uint8_t* su = srcU + y * srcURow;
                const uint8_t* sv = srcV + y * srcVRow;
                uint8_t* d = dstUV + y * dstStride;
                for (uint32_t x = 0; x < cw; ++x) {
                    d[2 * x] = su[x * srcUCol];
                    d[2 * x + 1] = sv[x * srcVCol];
                }
            }
        }
        return true;
    }

    if (pl.type == C2PlanarLayout::TYPE_RGB || pl.type == C2PlanarLayout::TYPE_RGBA) {
        const uint8_t* srcR = src.data()[C2PlanarLayout::PLANE_R];
        const uint8_t* srcG = src.data()[C2PlanarLayout::PLANE_G];
        const uint8_t* srcB = src.data()[C2PlanarLayout::PLANE_B];
        const int32_t rowInc = pl.planes[C2PlanarLayout::PLANE_R].rowInc;
        const int32_t colInc = pl.planes[C2PlanarLayout::PLANE_R].colInc;
        const bool isRgbaPacked = (colInc == 4 && srcG == srcR + 1 && srcB == srcR + 2);

        // 8-bit fixed-point (scale 256) RGB -> YUV coefficients
        const bool bt709 = (matrix == C2Color::MATRIX_BT709);
        const bool fullRange = (range == C2Color::RANGE_FULL);
        int32_t yr, yg, yb, yoff;
        int32_t ur, ug, ub;
        int32_t vr, vg, vb;
        if (bt709) {
            if (fullRange) {
                yr = 54; yg = 183; yb = 18; yoff = 0;
                ur = -29; ug = -99; ub = 128;
                vr = 128; vg = -116; vb = -12;
            } else {
                yr = 47; yg = 157; yb = 16; yoff = 16;
                ur = -26; ug = -87; ub = 112;
                vr = 112; vg = -102; vb = -10;
            }
        } else {
            // BT.601 default
            if (fullRange) {
                yr = 77; yg = 150; yb = 29; yoff = 0;
                ur = -43; ug = -85; ub = 128;
                vr = 128; vg = -107; vb = -21;
            } else {
                yr = 66; yg = 129; yb = 25; yoff = 16;
                ur = -38; ug = -74; ub = 112;
                vr = 112; vg = -94; vb = -18;
            }
        }

        const uint32_t hEven = h & ~1u;
        const uint32_t wEven = w & ~1u;
        if (isRgbaPacked) {
            for (uint32_t y = 0; y < hEven; y += 2) {
                const uint8_t* p0 = srcR + y * rowInc;
                const uint8_t* p1 = srcR + (y + 1) * rowInc;
                uint8_t* dy0 = dstY + y * dstStride;
                uint8_t* dy1 = dstY + (y + 1) * dstStride;
                uint8_t* duv = dstUV + (y / 2) * dstStride;
                for (uint32_t x = 0; x < wEven; x += 2) {
                    const uint32_t o0 = x * 4;
                    const uint32_t o1 = o0 + 4;
                    int32_t r00 = p0[o0], g00 = p0[o0 + 1], b00 = p0[o0 + 2];
                    int32_t r01 = p0[o1], g01 = p0[o1 + 1], b01 = p0[o1 + 2];
                    int32_t r10 = p1[o0], g10 = p1[o0 + 1], b10 = p1[o0 + 2];
                    int32_t r11 = p1[o1], g11 = p1[o1 + 1], b11 = p1[o1 + 2];

                    dy0[x]     = clampU8(((yr * r00 + yg * g00 + yb * b00 + 128) >> 8) + yoff);
                    dy0[x + 1] = clampU8(((yr * r01 + yg * g01 + yb * b01 + 128) >> 8) + yoff);
                    dy1[x]     = clampU8(((yr * r10 + yg * g10 + yb * b10 + 128) >> 8) + yoff);
                    dy1[x + 1] = clampU8(((yr * r11 + yg * g11 + yb * b11 + 128) >> 8) + yoff);

                    int32_t ra = (r00 + r01 + r10 + r11 + 2) >> 2;
                    int32_t ga = (g00 + g01 + g10 + g11 + 2) >> 2;
                    int32_t ba = (b00 + b01 + b10 + b11 + 2) >> 2;
                    duv[x]     = clampU8(((ur * ra + ug * ga + ub * ba + 128) >> 8) + 128);
                    duv[x + 1] = clampU8(((vr * ra + vg * ga + vb * ba + 128) >> 8) + 128);
                }
            }
        } else {
            for (uint32_t y = 0; y < h; ++y) {
                const uint8_t* pr = srcR + y * rowInc;
                const uint8_t* pg = srcG + y * rowInc;
                const uint8_t* pb = srcB + y * rowInc;
                uint8_t* dy = dstY + y * dstStride;
                uint8_t* duv = dstUV + (y / 2) * dstStride;
                for (uint32_t x = 0; x < w; ++x) {
                    int32_t r = pr[x * colInc];
                    int32_t g = pg[x * colInc];
                    int32_t b = pb[x * colInc];
                    dy[x] = clampU8(((yr * r + yg * g + yb * b + 128) >> 8) + yoff);
                    if ((y & 1u) == 0 && (x & 1u) == 0) {
                        duv[x]     = clampU8(((ur * r + ug * g + ub * b + 128) >> 8) + 128);
                        duv[x + 1] = clampU8(((vr * r + vg * g + vb * b + 128) >> 8) + 128);
                    }
                }
            }
        }
        return true;
    }

    ALOGE("Unsupported encoder input layout type=%u", pl.type);
    return false;
}

static size_t findStartCode(const uint8_t* data, size_t size, size_t pos, size_t* scLen) {
    for (size_t i = pos; i + 3 <= size; ++i) {
        if (data[i] == 0 && data[i + 1] == 0) {
            if (data[i + 2] == 1) {
                *scLen = 3;
                return i;
            }
            if (i + 4 <= size && data[i + 2] == 0 && data[i + 3] == 1) {
                *scLen = 4;
                return i;
            }
        }
    }
    *scLen = 0;
    return size;
}

std::vector<uint8_t> extractAnnexBCsd(const uint8_t* data, size_t size, bool isHevc) {
    std::vector<uint8_t> csd;
    size_t pos = 0;
    while (pos < size) {
        size_t scLen = 0;
        size_t sc = findStartCode(data, size, pos, &scLen);
        if (sc >= size || sc + scLen >= size) {
            break;
        }
        size_t naluStart = sc + scLen;
        size_t nextScLen = 0;
        size_t nextSc = findStartCode(data, size, naluStart, &nextScLen);

        uint8_t hdr = data[naluStart];
        bool isParamSet = false;
        if (isHevc) {
            uint8_t nalType = (hdr >> 1) & 0x3f;
            isParamSet = (nalType == 32 || nalType == 33 || nalType == 34);  // VPS, SPS, PPS
        } else {
            uint8_t nalType = hdr & 0x1f;
            isParamSet = (nalType == 7 || nalType == 8);  // SPS, PPS
        }

        if (isParamSet) {
            csd.insert(csd.end(), data + sc, data + nextSc);
        } else if (!csd.empty()) {
            // Stop once we hit the first slice after parameter sets.
            break;
        }
        pos = nextSc;
    }
    return csd;
}

}  // namespace droidloom::v4l2c2
