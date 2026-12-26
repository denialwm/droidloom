// Android's end of the wake alarms against droidloomd's: wake_alarms.rs
// compiles this, serves the socket named in the first argument and reads what
// each timer did.
#include <poll.h>
#include <stdio.h>
#include <sys/timerfd.h>

#include <droidloom/alarm.h>

#include <initializer_list>

using droidloom::HostAlarms;

static bool fires(int timer, int wait_ms) {
    pollfd ready{.fd = timer, .events = POLLIN, .revents = 0};
    uint64_t count;
    return poll(&ready, 1, wait_ms) == 1 && read(timer, &count, sizeof(count)) == sizeof(count);
}

int main(int, char** arguments) {
    HostAlarms host;
    if (!host.connect(arguments[1])) return perror("connect"), 1;
    if (host.arms(CLOCK_REALTIME) || host.arms(CLOCK_BOOTTIME)) return 1;
    for (const clockid_t clock : {CLOCK_REALTIME_ALARM, CLOCK_BOOTTIME_ALARM}) {
        if (!host.arms(clock)) return 1;
        const int timer = host.takeTimer(clock);
        timespec later;
        clock_gettime(clock == CLOCK_REALTIME_ALARM ? CLOCK_REALTIME : CLOCK_BOOTTIME, &later);
        later.tv_sec += 100;
        // An alarm in the past replaces the one 100 s ahead: it is due at once.
        if (host.set(clock, later) != 0) return perror("set"), 1;
        if (host.set(clock, {.tv_sec = 0, .tv_nsec = 1}) != 0) return perror("set"), 1;
        printf("%d", fires(timer, 2000));
        // And the other way round.
        if (host.set(clock, later) != 0) return perror("set"), 1;
        printf("%d", fires(timer, 100));
        itimerspec left{};
        timerfd_gettime(timer, &left);
        printf("%d", left.it_value.tv_sec > 90 && left.it_value.tv_sec <= 100);
        close(timer);
    }
    printf("\n");
    return 0;
}
