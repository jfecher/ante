// The runtime every Ante program is linked with
#include <errno.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <time.h>
#ifdef _WIN32
#include <direct.h>
#endif

#if defined(_MSC_VER) && !defined(__clang__)
#define ANTE_THREAD_LOCAL __declspec(thread)
#else
#define ANTE_THREAD_LOCAL _Thread_local
#endif

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#endif

// Frames of up to 16 times this many bytes are kept to be used again
#define ANTE_FRAME_CLASSES 32

// The number of fields of a thread's state which compiled code uses, which is thread::COUNT in
// src/mir/suspend.rs
#define ANTE_THREAD_FIELDS 5

// The frames a thread has freed, by size, for it to allocate again. These are on the heap
// rather than in a thread-local variable, since they are freed as the thread exits, by when
// its thread-local variables may be gone already.
typedef struct {
    void* freed[ANTE_FRAME_CLASSES];
} FrameCache;

// The state of a thread which unwinding and suspending go through. Its fields are
// - the frame of the handle expression being exited while a function returns in order to
//   unwind, or 1 while it returns in order to suspend. It is NULL otherwise.
// - the message the body of a handle last suspended with
// - the innermost and the outermost frame saved since that body started suspending
// - whether the handler case which last returned to its drive loop resumed in tail position
// - the thread's frame cache, which is in the same variable so that code which has the address
//   of the marker has it
ANTE_THREAD_LOCAL void* ante_abort_target[ANTE_THREAD_FIELDS + 1];

// The thread's frame cache, or NULL until it first frees a frame
#define frame_cache (*(FrameCache**)&ante_abort_target[ANTE_THREAD_FIELDS])

// For code which cannot refer to a thread-local variable
void** ante_abort_marker(void) {
    return ante_abort_target;
}


static void free_frame_cache(void* cache) {
    FrameCache* frames = cache;
    for (size_t class = 0; class < ANTE_FRAME_CLASSES; class++) {
        void* frame = frames->freed[class];
        while (frame) {
            void* next = *(void**)frame;
            free(frame);
            frame = next;
        }
    }
    free(frames);
}

// Has free_frame_cache called with the cache of each thread as it exits
#ifdef _WIN32
static DWORD frame_cache_key = FLS_OUT_OF_INDEXES;
static INIT_ONCE frame_cache_key_once = INIT_ONCE_STATIC_INIT;

static void NTAPI free_frame_cache_at_exit(void* cache) {
    if (!cache) return;
    // Anything this thread frees from here on starts a cache of its own again
    frame_cache = NULL;
    free_frame_cache(cache);
}

static BOOL CALLBACK create_frame_cache_key(PINIT_ONCE once, void* parameter, void** context) {
    frame_cache_key = FlsAlloc(free_frame_cache_at_exit);
    return frame_cache_key != FLS_OUT_OF_INDEXES;
}

static void free_at_thread_exit(FrameCache* cache) {
    if (!InitOnceExecuteOnce(&frame_cache_key_once, create_frame_cache_key, NULL, NULL)
        || !FlsSetValue(frame_cache_key, cache)) {
        abort();
    }
}
#else
static pthread_key_t frame_cache_key;
static pthread_once_t frame_cache_key_once = PTHREAD_ONCE_INIT;

static void free_frame_cache_at_exit(void* cache) {
    // Anything this thread frees from here on starts a cache of its own again
    frame_cache = NULL;
    free_frame_cache(cache);
}

static void create_frame_cache_key(void) {
    if (pthread_key_create(&frame_cache_key, free_frame_cache_at_exit) != 0) abort();
}

static void free_at_thread_exit(FrameCache* cache) {
    if (pthread_once(&frame_cache_key_once, create_frame_cache_key) != 0
        || pthread_setspecific(frame_cache_key, cache) != 0) {
        abort();
    }
}
#endif

// Which of the sizes frames are kept by a frame of the given size has
static size_t frame_class(size_t size) {
    return (size + 15) / 16;
}

// Allocates the frame a suspended function is saved in. Suspending and continuing a function
// allocates and frees one each time, which is most of what either costs, so a thread keeps
// the frames it frees.
void* ante_frame_alloc(size_t size) {
    size_t class = frame_class(size);
    if (class >= ANTE_FRAME_CLASSES) return malloc(size);
    FrameCache* cache = frame_cache;
    if (cache) {
        void* freed = cache->freed[class];
        if (freed) {
            cache->freed[class] = *(void**)freed;
            return freed;
        }
    }
    return malloc(class ? class * 16 : 16);
}

void ante_frame_free(void* frame, size_t size) {
    size_t class = frame_class(size);
    if (class >= ANTE_FRAME_CLASSES) {
        free(frame);
        return;
    }
    FrameCache* cache = frame_cache;
    if (!cache) {
        cache = calloc(1, sizeof(FrameCache));
        if (!cache) abort();
        free_at_thread_exit(cache);
        frame_cache = cache;
    }
    *(void**)frame = cache->freed[class];
    cache->freed[class] = frame;
}

/* Used by Ante's stdlib to write to stdout and stderr portably */
void ante_write_stdout(const char* data, size_t length) {
    fwrite(data, 1, length, stdout);
}

void ante_write_stderr(const char* data, size_t length) {
    fwrite(data, 1, length, stderr);
}

int ante_create_dir(const char* path) {
#ifdef _WIN32
    if (_mkdir(path) == 0) return 0;
#else
    if (mkdir(path, 0777) == 0) return 0;
#endif
    if (errno != EEXIST) return -1;

    struct stat info;
    return stat(path, &info) == 0 && (info.st_mode & S_IFMT) == S_IFDIR ? 0 : -1;
}

/* Nanoseconds on a monotonic clock where the platform has one */
int64_t ante_monotonic_nanos(void) {
    struct timespec time;
#if defined(CLOCK_MONOTONIC) && !defined(_WIN32)
    if (clock_gettime(CLOCK_MONOTONIC, &time) != 0) return 0;
#else
    if (timespec_get(&time, TIME_UTC) == 0) return 0;
#endif
    return (int64_t)time.tv_sec * 1000000000 + (int64_t)time.tv_nsec;
}

/* Block the calling thread for the given nanoseconds */
void ante_sleep_nanos(int64_t nanos) {
    if (nanos <= 0) return;
#ifdef _WIN32
    /* INFINITE is 0xFFFFFFFF, so sleep in chunks below it */
    for (int64_t ms = nanos / 1000000; ms > 0; ms -= INFINITE - 1) {
        Sleep((DWORD)(ms < INFINITE - 1 ? ms : INFINITE - 1));
    }
#else
    struct timespec time = { (time_t)(nanos / 1000000000), (long)(nanos % 1000000000) };
    nanosleep(&time, NULL);
#endif
}
