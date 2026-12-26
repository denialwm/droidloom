// The timers that wake the machine, which only the host's root may arm.
//
// Android's alarm service waits on them and reads them as on its own timers.
// droidloomd (wake_alarms.rs) makes both, hands them over and arms one for
// each HostAlarm record sent to it.
#pragma once

#include <errno.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include <initializer_list>

namespace droidloom {

// One alarm, at an absolute time of the timer's clock.
struct HostAlarm {
    uint32_t timer;
    uint32_t nanoseconds;
    int64_t seconds;
};
static_assert(sizeof(HostAlarm) == 16);

class HostAlarms {
public:
    HostAlarms() = default;
    HostAlarms(const HostAlarms&) = delete;
    HostAlarms& operator=(const HostAlarms&) = delete;
    ~HostAlarms() { disconnect(); }

    // False, with errno, when this host arms no timers.
    bool connect(const char* path = "/dev/socket/droidloom/alarm") {
        sockaddr_un address{};
        address.sun_family = AF_UNIX;
        if (strlen(path) >= sizeof(address.sun_path)) {
            errno = ENAMETOOLONG;
            return false;
        }
        strcpy(address.sun_path, path);
        link = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
        // The host answers at once; without an answer Android starts all the same.
        const timeval patience{.tv_sec = 2, .tv_usec = 0};
        if (link >= 0 &&
            setsockopt(link, SOL_SOCKET, SO_RCVTIMEO, &patience, sizeof(patience)) == 0 &&
            ::connect(link, reinterpret_cast<const sockaddr*>(&address), sizeof(address)) == 0 &&
            receiveTimers()) {
            return true;
        }
        const int error = errno;
        disconnect();
        errno = error;
        return false;
    }

    // Whether the host arms the timers of `clock`.
    bool arms(clockid_t clock) const { return link >= 0 && indexOf(clock) >= 0; }

    // The timer of a clock the host arms, once: the caller owns it from then on.
    int takeTimer(clockid_t clock) {
        const int timer = timers[indexOf(clock)];
        timers[indexOf(clock)] = -1;
        return timer;
    }

    // Never waits for the host: Android holds its alarm lock here.
    int set(clockid_t clock, const timespec& at) const {
        const HostAlarm alarm{static_cast<uint32_t>(indexOf(clock)),
                              static_cast<uint32_t>(at.tv_nsec), at.tv_sec};
        ssize_t sent;
        do {
            sent = send(link, &alarm, sizeof(alarm), MSG_NOSIGNAL | MSG_DONTWAIT);
        } while (sent < 0 && errno == EINTR);
        return sent == sizeof(alarm) ? 0 : -1;
    }

private:
    static int indexOf(clockid_t clock) {
        switch (clock) {
            case CLOCK_REALTIME_ALARM:
                return 0;
            case CLOCK_BOOTTIME_ALARM:
                return 1;
            default:
                return -1;
        }
    }

    bool receiveTimers() {
        char greeting;
        iovec bytes{.iov_base = &greeting, .iov_len = sizeof(greeting)};
        alignas(cmsghdr) char control[CMSG_SPACE(sizeof(timers))];
        msghdr message{};
        message.msg_iov = &bytes;
        message.msg_iovlen = 1;
        message.msg_control = control;
        message.msg_controllen = sizeof(control);
        ssize_t length;
        do {
            length = recvmsg(link, &message, MSG_CMSG_CLOEXEC);
        } while (length < 0 && errno == EINTR);
        if (length < 0) return false;
        const cmsghdr* rights = CMSG_FIRSTHDR(&message);
        if (length == 0 || rights == nullptr || rights->cmsg_level != SOL_SOCKET ||
            rights->cmsg_type != SCM_RIGHTS || rights->cmsg_len != CMSG_LEN(sizeof(timers))) {
            errno = EPROTO;
            return false;
        }
        memcpy(timers, CMSG_DATA(rights), sizeof(timers));
        return true;
    }

    void disconnect() {
        for (int* fd : {&link, &timers[0], &timers[1]}) {
            if (*fd >= 0) close(*fd);
            *fd = -1;
        }
    }

    int link = -1;
    int timers[2] = {-1, -1};
};

} // namespace droidloom
