/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "DroidloomImportRetention.h"
#include <cassert>
#include <fcntl.h>
#include <set>
#include <sys/eventfd.h>
#include <unistd.h>
#include <unordered_map>
#include <utility>

using android::DroidloomImportUse;
using android::trimDroidloomImports;
struct Entry {
    DroidloomImportUse use;
    // Whether the producer still holds the allocation.
    bool owned = true;
    int fd = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    explicit Entry(DroidloomImportUse u) : use(u) { assert(fd >= 0); }
    Entry(Entry&& e) noexcept : use(e.use), owned(e.owned), fd(std::exchange(e.fd, -1)) {}
    ~Entry() { if (fd >= 0) close(fd); }
    bool shared() const { return owned; }
};
using Cache = std::unordered_map<uint64_t, Entry>;
using Scene = std::map<uint64_t, DroidloomImportUse>;
DroidloomImportUse use(uint32_t layer = 1, uint32_t width = 1920, uint32_t height = 1080) {
    return {layer, width, height, 1};
}
const auto retireAll = [](uint64_t) { return true; };

void resizeAndRelease() {
    Cache cache;
    std::set<uint64_t> busy;
    auto retire = [&](uint64_t id) { return !busy.contains(id); };
    for (uint64_t frame = 1; frame <= 2000; ++frame) {
        auto u = use(1, 800 + frame);
        cache.try_emplace(frame, u);
        Scene scene{{frame, u}};
        // The preceding frame is still read by the GPU during this resize.
        busy = {frame - 1};
        const bool pending = trimDroidloomImports(cache, scene, retire);
        assert(pending == (frame > 1));
        assert(cache.size() == (frame == 1 ? 1 : 2));
        if (frame > 1) {
            const int fd = cache.at(frame - 1).fd;
            assert(fcntl(fd, F_GETFD) >= 0);
            busy.clear();
            // Same scene: release-driven cleanup needs no new content frame.
            assert(!trimDroidloomImports(cache, scene, retire));
            assert(fcntl(fd, F_GETFD) == -1);
            assert(cache.size() == 1);
        }
    }
}

// A decoder's dozen 720p buffers beside an app's four full-window ones: every
// allocation stays imported while both pools rotate.
void rotatingPoolsStayImported() {
    Cache cache;
    size_t retirements = 0;
    auto retire = [&](uint64_t) { ++retirements; return true; };
    for (uint64_t frame = 1; frame <= 2000; ++frame) {
        const uint64_t app = frame % 4 + 1, video = frame % 12 + 100;
        const auto a = use(1, 3392, 2400), v = use(2, 1280, 720);
        cache.try_emplace(app, a);
        cache.try_emplace(video, v);
        assert(!trimDroidloomImports(cache, Scene{{app, a}, {video, v}}, retire));
    }
    assert(cache.size() == 16 && retirements == 0);
}

// A buffer its producer freed leaves; the current one stays even then.
void producerReleases() {
    Cache cache;
    for (uint64_t id = 1; id <= 4; ++id) cache.try_emplace(id, use());
    cache.at(3).owned = false;
    cache.at(1).owned = false;
    assert(!trimDroidloomImports(cache, Scene{{1, use()}}, retireAll));
    assert(cache.size() == 3 && cache.contains(1) && !cache.contains(3));
}

// A hidden task sends no scene: its last scene stays, and what the producers
// freed after it leaves, the video's spares and the app's alike.
void hiddenTaskKeepsItsLastScene() {
    Cache cache;
    for (uint64_t id = 1; id <= 4; ++id) cache.try_emplace(id, use(1, 3392, 2400));
    for (uint64_t id = 100; id < 109; ++id) cache.try_emplace(id, use(2, 640, 480));
    const Scene last{{2, use(1, 3392, 2400)}, {104, use(2, 640, 480)}};
    assert(!trimDroidloomImports(cache, last, retireAll));
    assert(cache.size() == 13);
    for (auto& [id, entry] : cache) entry.owned = false;
    assert(!trimDroidloomImports(cache, last, retireAll));
    assert(cache.size() == 2 && cache.contains(2) && cache.contains(104));
}

void compatibleSpares() {
    Cache cache;
    for (uint64_t id = 1; id <= 8; ++id) cache.try_emplace(id, use());
    cache.try_emplace(9, use(1, 800)); // Obsolete dimensions.
    cache.try_emplace(10, use(2)); // Removed layer.
    auto wrongFormat = use();
    wrongFormat.format = 2;
    cache.try_emplace(11, wrongFormat);
    assert(!trimDroidloomImports(cache, Scene{{1, use()}}, retireAll));
    assert(cache.size() == 8);
    for (uint64_t id = 1; id <= 8; ++id) assert(cache.contains(id));
    // A task without layers keeps nothing.
    assert(!trimDroidloomImports(cache, {}, retireAll));
    assert(cache.empty());
}

int main() {
    resizeAndRelease();
    rotatingPoolsStayImported();
    producerReleases();
    hiddenTaskKeepsItsLastScene();
    compatibleSpares();
}
