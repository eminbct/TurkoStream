#pragma once
// Vulkan 1.2, Win64 ABI only. All handles are 64 bits. Unused tails of output
// records have oversized, aligned storage. No Vulkan SDK headers or import lib.
#include <cstdint>
#include <stdexcept>
namespace vk {
using U = uint32_t;
using H = uint64_t;
using P = const void *;
static_assert(sizeof(void *) == 8);
constexpr U nv12 = 1000156003, p010 = 1000156013, texture = 8, d3dFence = 8;
constexpr U src = 1, dst = 2, sampled = 4, storage = 8, mutableExtended = 8 | 256;
constexpr U external = ~1u, general = 1, transfer = 4096, all = 65536;
struct Extent { U w,h,d; };
struct App { U type; P next; const char *name; U version; const char *engine; U revision, api; };
struct Instance { U type; P next; U flags; P app; U layers; P layer; U extensions; P extension; };
struct Id { U type; P next; uint8_t uuid[16], driver[16], luid[8]; U mask, valid; };
struct Props { U type; P next; U api, driver, vendor, device, kind; char name[256]; H rest[128]; };
struct Features { U type; P next; U values[64]; };
struct Feature { U type; P next; U on; };
struct Family { U flags, count, bits; Extent granularity; };
struct Extension { char name[256]; U version; };
struct Queue { U type; P next; U flags, family, count; P priority; };
struct Device { U type; P next; U flags, count; P queues; U layers; P layer; U extensions; P extension, features; };
struct External { U type; P next; U kind; };
struct Format { U type; P next; U format, dim, tiling, usage, flags; };
struct Cap { U type; P next; U features, exports, compatible; };
struct Limits { U type; P next; Extent size; U levels, layers, samples; H bytes; };
struct Image { U type; P next; U flags, dim, format; Extent size; U levels,layers,samples,tiling,usage,mode,count; P families; U layout; };
struct View { U type; P next; U flags; H image; U dim,format,components[4],aspect,mip,levels,layer,layers; };
struct Wait { U type; P next; U flags,count; P semaphores,values; };
struct Required { H size, alignment; U types; };
struct Dedicated { U type; P next; H image, buffer; };
struct Import { U type; P next; U kind; HANDLE handle; P name; };
struct Allocate { U type; P next; H size; U index; };
struct Simple { U type; P next; U flags; };
struct Timeline { U type; P next; U kind; H value; };
struct ImportSync { U type; P next; H semaphore; U flags,kind; HANDLE handle; P name; };
struct Pool { U type; P next; U flags,family; };
struct Command { U type; P next; H pool; U level,count; };
struct Begin { U type; P next; U flags; P inheritance; };
struct Barrier { U type; P next; U before,after,oldLayout,newLayout,from,to; H image; U aspect,mip,levels,layer,layers; };
struct Slice { U aspect,mip,layer,layers; };
struct Copy { Slice from; int offset[3]; Slice to; int target[3]; Extent size; };
struct Values { U type; P next; U waits; P wait; U signals; P signal; };
struct Keyed { U type; P next; U count; P objects,keys,ms; U releases; P resources,outKeys; };
struct Submit { U type; P next; U waits; P wait,stage; U count; P commands; U signals; P signal; };

inline HMODULE loader;
inline FARPROC (WINAPI *proc)(H,const char *);
template<typename F> F load(const char *name) {
    FARPROC addr = GetProcAddress(loader,name);
    if (!addr) throw std::runtime_error(name);
    F fn;
    memcpy(&fn,&addr,sizeof(fn));
    return fn;
}
#define VK_FN(R,name,...) inline R (WINAPI *name)(__VA_ARGS__) = nullptr
VK_FN(int,CreateInstance,P,P,H*);
VK_FN(int,EnumeratePhysicalDevices,H,U*,H*);
VK_FN(void,GetPhysicalDeviceProperties2,H,Props*);
VK_FN(void,GetPhysicalDeviceFeatures2,H,Features*);
VK_FN(void,GetPhysicalDeviceQueueFamilyProperties,H,U*,Family*);
VK_FN(int,EnumerateDeviceExtensionProperties,H,P,U*,Extension*);
VK_FN(int,GetPhysicalDeviceImageFormatProperties2,H,const Format*,Limits*);
VK_FN(int,CreateDevice,H,P,P,H*);
VK_FN(void,GetDeviceQueue,H,U,U,H*);
VK_FN(int,WaitSemaphores,H,const Wait*,H);
VK_FN(int,CreateImageView,H,const View*,P,H*);
VK_FN(void,DestroyImageView,H,H,P);
VK_FN(int,CreateImage,H,P,P,H*);
VK_FN(void,GetImageMemoryRequirements,H,H,Required*);
VK_FN(int,AllocateMemory,H,P,P,H*);
VK_FN(int,BindImageMemory,H,H,H,H);
VK_FN(int,CreateSemaphore,H,P,P,H*);
VK_FN(int,CreateCommandPool,H,P,P,H*);
VK_FN(int,AllocateCommandBuffers,H,P,H*);
VK_FN(int,BeginCommandBuffer,H,P);
VK_FN(void,CmdPipelineBarrier,H,U,U,U,U,P,U,P,U,const Barrier*);
VK_FN(void,CmdCopyImage,H,H,U,H,U,U,const Copy*);
VK_FN(int,EndCommandBuffer,H);
VK_FN(int,CreateFence,H,P,P,H*);
VK_FN(int,QueueSubmit,H,U,const Submit*,H);
VK_FN(int,WaitForFences,H,U,const H*,U,H);
VK_FN(int,ResetFences,H,U,const H*);
VK_FN(void,DestroyFence,H,H,P);
VK_FN(void,DestroyCommandPool,H,H,P);
VK_FN(void,DestroySemaphore,H,H,P);
VK_FN(void,DestroyImage,H,H,P);
VK_FN(void,FreeMemory,H,H,P);
VK_FN(void,DestroyDevice,H,P);
VK_FN(void,DestroyInstance,H,P);
VK_FN(int,GetMemoryWin32HandlePropertiesKHR,H,U,HANDLE,Feature*);
VK_FN(int,ImportSemaphoreWin32HandleKHR,H,const ImportSync*);
#undef VK_FN
inline void init() {
    loader = LoadLibraryA("vulkan-1.dll");
    if (!loader) throw std::runtime_error("Vulkan loader unavailable");
    proc = load<decltype(proc)>("vkGetDeviceProcAddr");
#define LOAD(fn) fn = load<decltype(fn)>("vk" #fn)
    LOAD(WaitSemaphores); LOAD(CreateImageView); LOAD(DestroyImageView);
    LOAD(CreateInstance); LOAD(EnumeratePhysicalDevices); LOAD(GetPhysicalDeviceProperties2);
    LOAD(GetPhysicalDeviceFeatures2); LOAD(GetPhysicalDeviceQueueFamilyProperties);
    LOAD(EnumerateDeviceExtensionProperties); LOAD(GetPhysicalDeviceImageFormatProperties2);
    LOAD(CreateDevice); LOAD(GetDeviceQueue); LOAD(CreateImage); LOAD(GetImageMemoryRequirements);
    LOAD(AllocateMemory); LOAD(BindImageMemory); LOAD(CreateSemaphore); LOAD(CreateCommandPool);
    LOAD(AllocateCommandBuffers); LOAD(BeginCommandBuffer); LOAD(CmdPipelineBarrier); LOAD(CmdCopyImage);
    LOAD(EndCommandBuffer); LOAD(CreateFence); LOAD(QueueSubmit); LOAD(WaitForFences); LOAD(ResetFences);
    LOAD(DestroyFence); LOAD(DestroyCommandPool); LOAD(DestroySemaphore); LOAD(DestroyImage);
    LOAD(FreeMemory); LOAD(DestroyDevice); LOAD(DestroyInstance);
#undef LOAD
}
template<class F> void extension(H device, F &fn, const char *name) {
    FARPROC addr = proc(device,name);
    if (!addr) throw std::runtime_error(name);
    memcpy(&fn,&addr,sizeof(fn));
}
}
