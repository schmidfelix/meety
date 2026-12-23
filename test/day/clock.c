// Loaded into Meety for day.py: wall clock and uptime each get an offset from a shared file.
#include <time.h>
#include <sys/time.h>
#include <sys/mman.h>
#include <fcntl.h>
#include <stdlib.h>
#include <stdint.h>
#include <pthread.h>
#include <errno.h>
#include <dispatch/dispatch.h>
static volatile int64_t *off;
static int64_t get(int i){
  if(!off){ const char*p=getenv("DAY_CLOCK"); int f=p?open(p,O_RDONLY):-1; static int64_t z[2];
    void*m=f<0?MAP_FAILED:mmap(0,16,PROT_READ,MAP_SHARED,f,0); off=m==MAP_FAILED?z:m; }
  return off[i]; }
static void add(struct timespec*t,int64_t o){ int64_t n=(int64_t)t->tv_sec*1000000000+t->tv_nsec+o; t->tv_sec=n/1000000000; t->tv_nsec=n%1000000000; }
int my_cg(clockid_t c, struct timespec*t){ int r=clock_gettime(c,t); if(!r){ if(c==CLOCK_REALTIME) add(t,get(0)); else if(c!=CLOCK_PROCESS_CPUTIME_ID&&c!=CLOCK_THREAD_CPUTIME_ID) add(t,get(1)); } return r; }
int my_tod(struct timeval*t, void*z){ int r=gettimeofday(t,z); if(!r&&t){ int64_t n=(int64_t)t->tv_sec*1000000+t->tv_usec+get(0)/1000; t->tv_sec=n/1000000; t->tv_usec=n%1000000; } return r; }
time_t my_time(time_t*o){ struct timeval t; my_tod(&t,0); if(o)*o=t.tv_sec; return t.tv_sec; }
// Real waits notice within 50 ms that the clock was moved.
#define SLICE 50000000LL
static int64_t up(void){ return (int64_t)clock_gettime_nsec_np(CLOCK_UPTIME_RAW)+get(1); }
int my_sleep(const struct timespec*w, struct timespec*rem){ int64_t end=up()+(int64_t)w->tv_sec*1000000000+w->tv_nsec, l;
  while((l=end-up())>0){ if(l>SLICE)l=SLICE; struct timespec t={0,l}; nanosleep(&t,0);} if(rem){rem->tv_sec=0;rem->tv_nsec=0;} return 0; }
int my_cond(pthread_cond_t*c, pthread_mutex_t*m, const struct timespec*w){ int64_t n=w->tv_sec>1000000000?INT64_MAX/2:(int64_t)w->tv_sec*1000000000+w->tv_nsec;
  int64_t end=up()+n; if(n<=SLICE) return pthread_cond_timedwait_relative_np(c,m,w);
  struct timespec t={0,SLICE}; int r=pthread_cond_timedwait_relative_np(c,m,&t); return r==ETIMEDOUT&&up()<end?0:r; }
long my_sem(dispatch_semaphore_t s, dispatch_time_t w){ if(w==DISPATCH_TIME_FOREVER||w==DISPATCH_TIME_NOW||(int64_t)w<0) return dispatch_semaphore_wait(s,w);
  // Apple silicon counts mach ticks of 125/3 ns.
  int64_t end=(int64_t)(w*125/3)+get(1), l;
  while((l=end-up())>0){ if(l>SLICE)l=SLICE; if(!dispatch_semaphore_wait(s,dispatch_time(DISPATCH_TIME_NOW,l))) return 0; } return dispatch_semaphore_wait(s,DISPATCH_TIME_NOW); }
__attribute__((used,section("__DATA,__interpose"))) static struct{const void*a,*b;} ip[]={{my_cg,clock_gettime},{my_tod,gettimeofday},{my_time,time},{my_sleep,nanosleep},{my_cond,pthread_cond_timedwait_relative_np},{my_sem,dispatch_semaphore_wait}};
