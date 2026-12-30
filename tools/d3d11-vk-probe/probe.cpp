#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <wrl/client.h>
#include <algorithm>
#include <chrono>
#include <iostream>
#include <iomanip>
#include <vector>
#include <string>
#undef CreateSemaphore
#include "vk_min.h"

using namespace vk;
using Microsoft::WRL::ComPtr;
using namespace std;
constexpr U width = 256, height = 128, timeout = 2000, cycles = 1000;
#define CHECK(call) do { auto code_ = (call); if (code_ != 0) throw runtime_error(\
    string(#call) + " returned " + to_string(code_)); } while (0)

struct Nt {
    HANDLE h = nullptr;
    ~Nt() { if (h) CloseHandle(h); }
};
struct Gpu {
    ComPtr<ID3D11Device5> dx;
    ComPtr<ID3D11DeviceContext4> ctx;
    H instance{}, physical{}, device{}, queue{};
    U family{};
    bool timeline{}, keyed{};
    ~Gpu() {
        if (device) DestroyDevice(device,nullptr);
        if (instance) DestroyInstance(instance,nullptr);
    }

    void start() {
        init();
        ComPtr<ID3D11Device> base;
        ComPtr<ID3D11DeviceContext> context;
        CHECK(D3D11CreateDevice(nullptr,D3D_DRIVER_TYPE_HARDWARE,nullptr,0,nullptr,0,
                               D3D11_SDK_VERSION,&base,nullptr,&context));
        CHECK(base.As(&dx));
        CHECK(context.As(&ctx));
        ComPtr<IDXGIDevice> link;
        ComPtr<IDXGIAdapter> adapter;
        DXGI_ADAPTER_DESC desc{};
        CHECK(base.As(&link));
        CHECK(link->GetAdapter(&adapter));
        CHECK(adapter->GetDesc(&desc));

        App app{0,nullptr,"ts-probe",1,nullptr,0,(1u<<22)|(2u<<12)};
        Instance create{1,nullptr,0,&app};
        CHECK(CreateInstance(&create,nullptr,&instance));
        U n = 0;
        CHECK(EnumeratePhysicalDevices(instance,&n,nullptr));
        vector<H> devices(n);
        CHECK(EnumeratePhysicalDevices(instance,&n,devices.data()));
        for (H pd : devices) {
            Id id{1000071004};
            Props props{1000059001,&id};
            GetPhysicalDeviceProperties2(pd,&props);
            if (!id.valid || memcmp(&desc.AdapterLuid,id.luid,8)) continue;
            physical = pd;
            cout << "{\n  \"gpu\": " << quoted(props.name) << ", \"vk_driver\": " << props.driver
                 << ", \"luid_match\": true, \"luid_bytes\": \"" << hex << setfill('0');
            for (auto b : id.luid) cout << setw(2) << unsigned(b);
            cout << dec << "\",\n";
            break;
        }
        if (!physical) throw runtime_error("no Vulkan device matches DXGI LUID");
        GetPhysicalDeviceQueueFamilyProperties(physical,&n,nullptr);
        vector<Family> families(n);
        GetPhysicalDeviceQueueFamilyProperties(physical,&n,families.data());
        while (family < n && !(families[family].flags & 2)) ++family;
        if (family == n) throw runtime_error("no compute queue");
        CHECK(EnumerateDeviceExtensionProperties(physical,nullptr,&n,nullptr));
        vector<Extension> extensions(n);
        CHECK(EnumerateDeviceExtensionProperties(physical,nullptr,&n,extensions.data()));
        vector<const char*> enabled;
        auto enable = [&](const char *name) {
            for (auto &ext : extensions) if (!strcmp(ext.name,name)) {
                enabled.push_back(name);
                return true;
            }
            return false;
        };
        if (!enable("VK_KHR_external_memory_win32")) throw runtime_error("no NT import");
        Feature counter{1000207000}, yuv{1000156004,&counter};
        Features features{1000059000,&yuv};
        GetPhysicalDeviceFeatures2(physical,&features);
        timeline = counter.on && enable("VK_KHR_external_semaphore_win32");
        keyed = enable("VK_KHR_win32_keyed_mutex");
        cout << boolalpha << "  \"external_timeline\": " << timeline << ", \"keyed_mutex\": " << keyed
             << ", \"array_slices\": 2, \"p010_shift\": 6, \"width\": " << width << ", \"height\": " << height << ", \"timeout_ms\": " << timeout << ",\n";
        float priority = 1;
        Queue q{2,nullptr,0,family,1,&priority};
        Device ci{3,&yuv,0,1,&q,0,nullptr,U(enabled.size()),enabled.data()};
        CHECK(CreateDevice(physical,&ci,nullptr,&device));
        GetDeviceQueue(device,family,0,&queue);
        extension(device,GetMemoryWin32HandlePropertiesKHR,"vkGetMemoryWin32HandlePropertiesKHR");
        if (timeline) extension(device,ImportSemaphoreWin32HandleKHR,"vkImportSemaphoreWin32HandleKHR");
    }

    bool supports(U format,U usage,U flags) {
        External nt{1000071000,nullptr,texture};
        Format info{1000059004,&nt,format,1,0,usage,flags};
        Cap cap{1000071001};
        Limits out{1000059003,&cap};
        int result = GetPhysicalDeviceImageFormatProperties2(physical,&info,&out);
        if (result == -11) return false; // VK_ERROR_FORMAT_NOT_SUPPORTED
        CHECK(result);
        return (cap.features & 4) && (cap.compatible & texture);
    }
};

struct Surface {
    ComPtr<ID3D11Texture2D> tex;
    ComPtr<IDXGIKeyedMutex> mutex;
    H device{}, image{}, memory{}, views[2]{};
    ~Surface() {
        for (H view : views) if (view) DestroyImageView(device,view,nullptr);
        if (image) DestroyImage(device,image,nullptr);
        if (memory) FreeMemory(device,memory,nullptr);
    }
    void open(Gpu &g,D3D11_TEXTURE2D_DESC desc,U format,U usage,bool keyed) {
        device = g.device;
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE |
            (keyed ? D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX : D3D11_RESOURCE_MISC_SHARED);
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        if (usage & storage) desc.BindFlags |= D3D11_BIND_UNORDERED_ACCESS;
        CHECK(g.dx->CreateTexture2D(&desc,nullptr,&tex));
        if (keyed) CHECK(tex.As(&mutex));
        ComPtr<IDXGIResource1> resource;
        CHECK(tex.As(&resource));
        Nt nt;
        CHECK(resource->CreateSharedHandle(nullptr,DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE,nullptr,&nt.h));
        External ext{1000072001,nullptr,texture};
        Image ci{14,&ext,mutableExtended,1,format,{width,height,1},1,1,1,0,usage};
        CHECK(CreateImage(device,&ci,nullptr,&image));
        Required req{};
        GetImageMemoryRequirements(device,image,&req);
        Feature win{1000073002};
        CHECK(GetMemoryWin32HandlePropertiesKHR(device,texture,nt.h,&win));
        DWORD index;
        if (!_BitScanForward(&index,req.types & win.on)) throw runtime_error("no compatible memory type");
        Dedicated dedicated{1000127001,nullptr,image};
        Import from{1000073000,&dedicated,texture,nt.h};
        Allocate alloc{5,&from,req.size,index};
        CHECK(AllocateMemory(device,&alloc,nullptr,&memory));
        CHECK(BindImageMemory(device,image,memory,0));
        for (U p=0; p<2; ++p) {
            U planeFormat = (format == nv12 ? 9u : 70u) + p*7; // R8/RG8 or R16/RG16 UNORM
            View view{15,nullptr,0,image,1,planeFormat,{},16u<<p,0,1,0,1};
            CHECK(CreateImageView(device,&view,nullptr,&views[p]));
        }
    }
};

DWORD handles() {
    DWORD count;
    if (!GetProcessHandleCount(GetCurrentProcess(),&count)) throw runtime_error("handle count failed");
    return count;
}

struct Trial {
    Gpu &gpu;
    H dev, pool{}, cmd{}, done{}, semaphore{};
    Surface input,output;
    ComPtr<ID3D11Texture2D> stage, decoder;
    ComPtr<ID3D11Fence> fence;
    Nt event;
    explicit Trial(Gpu &g) : gpu(g), dev(g.device) {}
    ~Trial() {
        if (done) DestroyFence(dev,done,nullptr);
        if (pool) DestroyCommandPool(dev,pool,nullptr);
        if (semaphore) DestroySemaphore(dev,semaphore,nullptr);
    }

    void prepare(U format,bool keyed,bool writable) {
        D3D11_TEXTURE2D_DESC desc{width,height,1,1,format == nv12 ? DXGI_FORMAT_NV12 : DXGI_FORMAT_P010,
                                  {1,0},D3D11_USAGE_DEFAULT};
        input.open(gpu,desc,format,src | sampled,keyed);
        output.open(gpu,desc,format,dst | sampled | (writable ? storage : 0),keyed);
        desc.ArraySize = 2;
        CHECK(gpu.dx->CreateTexture2D(&desc,nullptr,&decoder));
        desc.ArraySize = 1;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        CHECK(gpu.dx->CreateTexture2D(&desc,nullptr,&stage));
        if (!keyed) {
            Nt nt;
            CHECK(gpu.dx->CreateFence(0,D3D11_FENCE_FLAG_SHARED,IID_PPV_ARGS(&fence)));
            CHECK(fence->CreateSharedHandle(nullptr,GENERIC_ALL,nullptr,&nt.h));
            Timeline counter{1000207002,nullptr,1};
            Simple sem{9,&counter};
            CHECK(CreateSemaphore(dev,&sem,nullptr,&semaphore));
            ImportSync from{1000078000,nullptr,semaphore,0,d3dFence,nt.h};
            CHECK(ImportSemaphoreWin32HandleKHR(dev,&from));
            event.h = CreateEventW(nullptr,FALSE,FALSE,nullptr);
            if (!event.h) throw runtime_error("event creation failed");
        }
        Simple sync{8};
        CHECK(CreateFence(dev,&sync,nullptr,&done));
        Pool pc{39,nullptr,0,gpu.family};
        CHECK(CreateCommandPool(dev,&pc,nullptr,&pool));
        Command alloc{40,nullptr,pool,0,1};
        CHECK(AllocateCommandBuffers(dev,&alloc,&cmd));
        Begin begin{42};
        CHECK(BeginCommandBuffer(cmd,&begin));
        Barrier images[2]{
            {45,nullptr,0,2048,general,general,external,gpu.family,input.image,1,0,1,0,1},
            {45,nullptr,0,4096,general,general,external,gpu.family,output.image,1,0,1,0,1}};
        CmdPipelineBarrier(cmd,all,transfer,0,0,nullptr,0,nullptr,2,images);
        // Swap the two horizontal halves of each plane. UV extents count pairs.
        for (U p = 0; p < 2; ++p) {
            Slice plane{16u<<p,0,0,1};
            int half = width >> (1+p);
            Copy regions[2]{
                {plane,{0},plane,{half,0,0},{U(half),height>>p,1}},
                {plane,{half,0,0},plane,{0},{U(half),height>>p,1}}};
            CmdCopyImage(cmd,input.image,general,output.image,general,2,regions);
        }
        for (auto &b : images) {
            swap(b.before,b.after);
            swap(b.from,b.to);
        }
        CmdPipelineBarrier(cmd,transfer,all,0,0,nullptr,0,nullptr,2,images);
        CHECK(EndCommandBuffer(cmd));
    }

    void submit(H value) {
        H signal = value+1;
        H memory[]{input.memory,output.memory}, keys[]{1,1};
        U ms[]{timeout,timeout};
        Keyed keyed{1000075000,nullptr,2,memory,keys,ms,2,memory,keys};
        Values timeline{1000207003,nullptr,1,&value,1,&signal};
        Submit info{4,semaphore ? P(&timeline) : P(&keyed),U(!!semaphore),&semaphore,&all,1,&cmd,U(!!semaphore),&semaphore};
        if (semaphore) {
            // Bound the wait before placing a dependency on the GPU queue.
            Wait wait{1000207004,nullptr,0,1,&semaphore,&value};
            CHECK(WaitSemaphores(dev,&wait,H(timeout)*1000000));
        }
        CHECK(ResetFences(dev,1,&done));
        CHECK(QueueSubmit(gpu.queue,1,&info,done));
        int result = WaitForFences(dev,1,&done,1,H(timeout)*1000000);
        if (result) {
            // Never free resources still referenced by an in-flight queue.
            cerr << "Vulkan completion failed: " << result << endl;
            ExitProcess(2);
        }
        if (fence) {
            CHECK(fence->SetEventOnCompletion(signal,event.h));
            CHECK(WaitForSingleObject(event.h,timeout));
            // RIFE can repeat a computation. Publish its final result with a
            // separate queue signal, after the last compute fence has fired.
            ++signal;
            Values finalValue{1000207003,nullptr,0,nullptr,1,&signal};
            Submit publish{4,&finalValue,0,nullptr,nullptr,0,nullptr,1,&semaphore};
            CHECK(ResetFences(dev,1,&done));
            CHECK(QueueSubmit(gpu.queue,1,&publish,done));
            if (WaitForFences(dev,1,&done,1,H(timeout)*1000000)) {
                cerr << "final signal timeout" << endl;
                ExitProcess(2);
            }
            CHECK(fence->SetEventOnCompletion(signal,event.h));
            CHECK(WaitForSingleObject(event.h,timeout));
            if (fence->GetCompletedValue() != signal) throw runtime_error("incorrect D3D fence value");
        }
    }

    template<class T> void run() {
        vector<T> pattern(width*height*3/2);
        auto *ctx = gpu.ctx.Get();
        DWORD before = 0, initial = handles();
        chrono::steady_clock::time_point start;
        constexpr U warmup = 512;
        for (U i = 0; i < cycles+warmup; ++i) {
            if (i == warmup) {
                before = handles();
                start = chrono::steady_clock::now();
            }
            for (U j = 0; j < pattern.size(); ++j) {
                U sample = j*37 + (j/width)*11 + i*73;
                pattern[j] = sizeof(T)==2 ? T((sample & 1023)<<6) : T(sample);
            }
            if (!fence) {
                CHECK(input.mutex->AcquireSync(0,timeout));
                CHECK(output.mutex->AcquireSync(0,timeout));
            }
            U slice = i & 1;
            ctx->UpdateSubresource(decoder.Get(),slice,nullptr,pattern.data(),width*sizeof(T),0);
            D3D11_BOX box{0,0,0,width,height,1};
            ctx->CopySubresourceRegion(input.tex.Get(),0,0,0,0,decoder.Get(),slice,&box);
            H value = 3*i+1;
            if (fence) {
                CHECK(ctx->Signal(fence.Get(),value));
            } else {
                CHECK(input.mutex->ReleaseSync(1));
                CHECK(output.mutex->ReleaseSync(1));
            }
            ctx->Flush();
            submit(value);
            if (!fence) {
                CHECK(input.mutex->AcquireSync(1,timeout));
                CHECK(input.mutex->ReleaseSync(0));
                CHECK(output.mutex->AcquireSync(1,timeout));
            }
            ctx->CopyResource(stage.Get(),output.tex.Get());
            if (!fence) CHECK(output.mutex->ReleaseSync(0));
            ctx->Flush();
            D3D11_MAPPED_SUBRESOURCE map{};
            ULONGLONG end = GetTickCount64()+timeout;
            for (;;) {
                HRESULT hr = ctx->Map(stage.Get(),0,D3D11_MAP_READ,D3D11_MAP_FLAG_DO_NOT_WAIT,&map);
                if (hr != DXGI_ERROR_WAS_STILL_DRAWING) { CHECK(hr); break; }
                if (GetTickCount64() >= end) throw runtime_error("staging timeout");
                SwitchToThread();
            }
            bool correct = true;
            for (U y=0; y<height*3/2; ++y) {
                auto row = static_cast<const uint8_t*>(map.pData) + y*map.RowPitch;
                auto expected = pattern.data()+y*width;
                constexpr U half = width*sizeof(T)/2;
                correct &= !memcmp(row,expected+width/2,half) && !memcmp(row+half,expected,half);
            }
            ctx->Unmap(stage.Get(),0);
            if (!correct) throw runtime_error("plane mismatch at iteration " + to_string(i));
        }
        auto elapsed = chrono::duration<double,milli>(chrono::steady_clock::now()-start);
        DWORD after = handles();
        cout << "\"iterations\": " << cycles << ", \"warmup\": " << warmup
             << ", \"bit_exact\": true, \"elapsed_ms\": " << fixed << setprecision(2) << elapsed.count()
             << ", \"handles_at_start\": " << initial << ", \"handles_before\": " << before << ", \"handles_after\": " << after;
        if (after > before) { cout << ", "; throw runtime_error("process handle count increased"); }
        cout << ", \"passed\": true";
    }
};

int main() try {
    SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    Gpu gpu;
    gpu.start();
    bool ok = true;
    for (U format : {nv12,p010}) {
        bool write = gpu.supports(format,sampled | storage,mutableExtended);
        cout << "  \"" << (format == nv12 ? "NV12" : "P010") << "\": {\n"
             << "    \"sampled\": " << gpu.supports(format,sampled,0)
             << ", \"storage\": " << gpu.supports(format,storage,0)
             << ", \"sampled_mutable_extended\": " << gpu.supports(format,sampled,mutableExtended)
             << ", \"sampled_storage_mutable_extended\": " << write << ",\n";
        for (bool keyed : {false,true}) {
            cout << "    \"" << (keyed ? "keyed_mutex" : "fence") << "\": {" << flush;
            try {
                if (!(keyed ? gpu.keyed : gpu.timeline)) throw runtime_error("extension unavailable");
                Trial t(gpu);
                if (!gpu.supports(format,src | sampled,mutableExtended) ||
                    !gpu.supports(format,dst | sampled | (write ? storage : 0),mutableExtended))
                    throw runtime_error("combined transfer usage unsupported");
                t.prepare(format,keyed,write);
                cout << "\"plane_views\": true, ";
                if (format == nv12) t.run<uint8_t>();
                else t.run<uint16_t>();
            } catch (const exception &error) {
                ok = false;
                cout << "\"passed\": false, \"error\": " << quoted(error.what());
            }
            cout << (keyed ? "}\n" : "},\n");
        }
        cout << (format == nv12 ? "  },\n" : "  }\n");
    }
    cout << "}\n";
    return ok ? 0 : 1;
} catch (const exception &e) {
    cerr << e.what() << endl;
    return 2;
}
