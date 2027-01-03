// The runtime every Ante program is linked with
#include <errno.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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

// A drop built at runtime, kept until the program ends since a function value may hold it
// TODO: Free an interned drop once nothing refers to it
typedef struct InternedDrop {
    struct InternedDrop* next;
    size_t size;
    uint64_t hash;
    // Its fields are pointers and 64-bit integers
    uint64_t value[];
} InternedDrop;

static InternedDrop** interned_drops;
static size_t interned_drop_buckets;
static size_t interned_drop_count;

#ifdef _WIN32
static SRWLOCK interned_drops_lock = SRWLOCK_INIT;
#define lock_interned_drops() AcquireSRWLockExclusive(&interned_drops_lock)
#define unlock_interned_drops() ReleaseSRWLockExclusive(&interned_drops_lock)
#else
static pthread_mutex_t interned_drops_lock = PTHREAD_MUTEX_INITIALIZER;
#define lock_interned_drops() pthread_mutex_lock(&interned_drops_lock)
#define unlock_interned_drops() pthread_mutex_unlock(&interned_drops_lock)
#endif

static void grow_interned_drops(void) {
    size_t buckets = interned_drop_buckets == 0 ? 64 : interned_drop_buckets * 2;
    InternedDrop** grown = calloc(buckets, sizeof(InternedDrop*));
    if (grown == NULL) abort();
    for (size_t bucket = 0; bucket < interned_drop_buckets; bucket++) {
        InternedDrop* entry = interned_drops[bucket];
        while (entry != NULL) {
            InternedDrop* next = entry->next;
            entry->next = grown[entry->hash & (buckets - 1)];
            grown[entry->hash & (buckets - 1)] = entry;
            entry = next;
        }
    }
    free(interned_drops);
    interned_drops = grown;
    interned_drop_buckets = buckets;
}

// Returns the kept copy of the `size` bytes at `value`
void* ante_intern_drop(const void* value, size_t size) {
    uint64_t hash = 0xcbf29ce484222325u;
    for (size_t i = 0; i < size; i++) {
        hash = (hash ^ ((const unsigned char*)value)[i]) * 0x100000001b3u;
    }
    lock_interned_drops();
    if (interned_drop_count >= interned_drop_buckets) grow_interned_drops();
    InternedDrop** bucket = &interned_drops[hash & (interned_drop_buckets - 1)];
    InternedDrop* entry = *bucket;
    while (entry != NULL && !(entry->hash == hash && entry->size == size && memcmp(entry->value, value, size) == 0)) {
        entry = entry->next;
    }
    if (entry == NULL) {
        entry = malloc(sizeof(InternedDrop) + size);
        if (entry == NULL) abort();
        entry->next = *bucket;
        entry->size = size;
        entry->hash = hash;
        memcpy(entry->value, value, size);
        *bucket = entry;
        interned_drop_count++;
    }
    unlock_interned_drops();
    return entry->value;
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
