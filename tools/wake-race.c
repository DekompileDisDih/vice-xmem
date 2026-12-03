/* Stress for Wine's wait-on-address wake race (see wake-race.sh).
 *
 * Waiters that time out on their own while wakers remove them. With the race
 * the queue of waiters gets damaged: the next thread to walk it faults or
 * never comes back, and behind it nothing moves any more.
 *
 * Exit code: 0 ran to the end, 2 the counters stood still, else it crashed. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

NTSYSAPI NTSTATUS NTAPI RtlWaitOnAddress(const void *, const void *, SIZE_T, const LARGE_INTEGER *);
NTSYSAPI void NTAPI RtlWakeAddressSingle(const void *);
NTSYSAPI void NTAPI RtlWakeAddressAll(const void *);

#define SLOTS 4
#define WAITERS 24
#define WAKERS 12

static LONG words[SLOTS * 4];               /* 16 bytes apart: a queue each */
static volatile LONG stop;
static volatile LONG64 waits, wakes;

/* Writes over the stack the waiter's queue entry lay on. */
static __attribute__((noinline)) void scribble(unsigned seed)
{
    volatile ULONG_PTR junk[48];
    for (int i = 0; i < 48; i++) junk[i] = (i & 1) ? 8 : (ULONG_PTR)-2;
    (void)junk[seed % 48];
}

static DWORD WINAPI waiter(void *arg)
{
    unsigned n = (unsigned)(ULONG_PTR)arg;
    LONG zero = 0;
    while (!stop)
    {
        LARGE_INTEGER timeout;
        timeout.QuadPart = -(LONGLONG)(1 + (n++ % 7)) * 100;    /* 10 to 70 us from now */
        RtlWaitOnAddress(&words[(n % SLOTS) * 4], &zero, sizeof(LONG), &timeout);
        scribble(n);
        InterlockedIncrement64(&waits);
    }
    return 0;
}

static DWORD WINAPI waker(void *arg)
{
    unsigned n = (unsigned)(ULONG_PTR)arg;
    while (!stop)
    {
        if (n++ & 8) RtlWakeAddressAll(&words[(n % SLOTS) * 4]);
        else RtlWakeAddressSingle(&words[(n % SLOTS) * 4]);
        InterlockedIncrement64(&wakes);
    }
    return 0;
}

int main(int argc, char **argv)
{
    int secs = argc > 1 ? atoi(argv[1]) : 30, still = 0;
    LONG64 before = 0;

    for (int i = 0; i < WAITERS; i++) CloseHandle(CreateThread(NULL, 0, waiter, (void *)(ULONG_PTR)(i * 977), 0, NULL));
    for (int i = 0; i < WAKERS; i++) CloseHandle(CreateThread(NULL, 0, waker, (void *)(ULONG_PTR)(i * 31), 0, NULL));
    for (int s = 1; s <= secs; s++)
    {
        Sleep(1000);
        LONG64 now = waits + wakes;
        still = now == before ? still + 1 : 0;
        before = now;
        if (still == 2)
        {
            printf("stood still after %d s (%lld waits, %lld wakes)\n", s - 2, (long long)waits, (long long)wakes);
            fflush(stdout);
            TerminateProcess(GetCurrentProcess(), 2);
        }
    }
    printf("ran %d s (%lld waits, %lld wakes)\n", secs, (long long)waits, (long long)wakes);
    fflush(stdout);
    /* Not ExitProcess: the threads still run, and nothing here is worth a clean end. */
    TerminateProcess(GetCurrentProcess(), 0);
    return 0;
}
