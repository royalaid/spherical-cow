#define _GNU_SOURCE
#include <dlfcn.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>
#include <sys/wait.h>
#include <sys/types.h>
static double t0; static FILE*out;
static double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e3+t.tv_nsec/1e6;}
__attribute__((constructor)) static void c(){const char*p=getenv("COWTRACE");out=fopen(p?p:"/dev/null","a");t0=now();fprintf(out,"== ctor pid %d\n",getpid());unsetenv("LD_PRELOAD");}
__attribute__((destructor)) static void d(){fprintf(out,"%8.3f exit\n",now()-t0);fclose(out);}
#define R(n) static __typeof__(n)*r;if(!r)r=dlsym(RTLD_NEXT,#n);double a=now();
#define L(...) do{double b=now();fprintf(out,"%8.3f +%7.3f ",a-t0,b-a);fprintf(out,__VA_ARGS__);fputc('\n',out);}while(0)
int posix_spawnp(pid_t*p,const char*f,const posix_spawn_file_actions_t*x,const posix_spawnattr_t*y,char*const*v,char*const*e){R(posix_spawnp)int k=r(p,f,x,y,v,e);L("spawn %d %s %s %s",*p,v[1]?v[1]:"",v[1]&&v[2]?v[2]:"",v[1]&&v[2]&&v[3]?v[3]:"");return k;}
pid_t waitpid(pid_t p,int*s,int o){R(waitpid)pid_t k=r(p,s,o);L("waitpid %d",k);return k;}
int btrfs_util_subvolume_snapshot(const char*s,const char*d,int f,void*u,void*q){static int(*r)(const char*,const char*,int,void*,void*);if(!r)r=dlsym(RTLD_NEXT,"btrfs_util_subvolume_snapshot");double a=now();int k=r(s,d,f,u,q);L("SNAPSHOT rc=%d",k);return k;}
int rename(const char*x,const char*y){R(rename)int k=r(x,y);L("rename -> %s",y);return k;}
int unlink(const char*x){R(unlink)int k=r(x);L("unlink %s",x);return k;}
int rmdir(const char*x){R(rmdir)int k=r(x);L("rmdir");return k;}
ssize_t write(int f,const void*b,size_t n){static ssize_t(*r)(int,const void*,size_t);if(!r)r=dlsym(RTLD_NEXT,"write");double a=now();ssize_t k=r(f,b,n);if(f>2)L("write %zu",n);return k;}
