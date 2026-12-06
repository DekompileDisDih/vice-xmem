//! Stage 1 GPU verification for DXIL SM 6.6 `RayQuery` (`TraceRayInline`)
//! emission on live DXR 1.1 hardware (AMD RDNA 4 / vkd3d-proton / Windows).

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::bitcode::{Attr, Bin, Cast, Term};
use super::host::Host;
use super::rayquery::ray_flags;
use super::shader::{ROOT_CBV_SPACE, SLOT_TLAS, Shader};
use super::validator;

/// Emits a 4-lane compute shader that traces 4 rays against root RTAS
/// `t<SLOT_TLAS>, space 1` and writes 7 dwords per lane into root UAV `u0, space 1`:
/// `[status, t_bits, u_bits, v_bits, instance_id, prim_idx, front_face]`.
fn build_rayquery_test_shader() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([4, 1, 1]);
    let entry = s.entry;

    let tlas = s.root_rtas_handle(SLOT_TLAS);
    let out = s.root_uav_handle(0);

    // tid = SV_DispatchThreadID.x (0..3)
    let zero = s.m.i32(0);
    let tid = s.op(entry, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[zero]);

    // Select per-lane ray origin:
    // lane 0: (0.25, 0.25, 0.0) -> hits Instance 0x1111, Prim 0 at t = 2.0
    // lane 1: (10.25, 0.25, 0.0) -> hits Instance 0x2222, Prim 0 at t = 2.0
    // lane 2: (0.75, 0.75, 0.0) -> hits Instance 0x1111, Prim 1 at t = 4.0
    // lane 3: (-5.0, -5.0, 0.0) -> miss (status = 0)
    let k1 = s.m.i32(1);
    let k2 = s.m.i32(2);
    let k3 = s.m.i32(3);
    let is1 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k1);
    let is2 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k2);
    let is3 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k3);

    let f0 = s.m.f32(0.0f32.to_bits());
    let f1 = s.m.f32(1.0f32.to_bits());
    let f025 = s.m.f32(0.25f32.to_bits());
    let f075 = s.m.f32(0.75f32.to_bits());
    let f1025 = s.m.f32(10.25f32.to_bits());
    let fm5 = s.m.f32((-5.0f32).to_bits());
    let f001 = s.m.f32(0.01f32.to_bits());
    let f100 = s.m.f32(100.0f32.to_bits());

    let ox = s.m.select(entry, is1, f1025, f025);
    let ox = s.m.select(entry, is2, f075, ox);
    let ox = s.m.select(entry, is3, fm5, ox);

    let oy = s.m.select(entry, is2, f075, f025);
    let oy = s.m.select(entry, is3, fm5, oy);

    let rq = s.allocate_ray_query(entry, ray_flags::FORCE_OPAQUE);
    let rf = s.m.i32(ray_flags::FORCE_OPAQUE);
    let mask = s.m.i32(0xFF);
    s.ray_query_trace_inline(entry, rq, tlas, rf, mask, [ox, oy, f0], f001, [f0, f0, f1], f100);

    let loop_bb = s.m.new_block();
    let done_bb = s.m.new_block();
    s.m.terminate(entry, Term::Br(loop_bb));

    let more = s.ray_query_proceed(loop_bb, rq);
    s.m.terminate(loop_bb, Term::CondBr(more, loop_bb, done_bb));

    let status = s.ray_query_committed_status(done_bb, rq);
    let t_val = s.ray_query_committed_t(done_bb, rq);
    let [u_val, v_val] = s.ray_query_committed_barycentrics(done_bb, rq);
    let inst_id = s.ray_query_committed_instance_id(done_bb, rq);
    let prim_idx = s.ray_query_committed_primitive_index(done_bb, rq);
    let ff_i1 = s.ray_query_committed_front_face(done_bb, rq);
    let ff = s.m.cast(done_bb, Cast::ZExt, ff_i1, s.t.i32);

    let t_bits = s.m.cast(done_bb, Cast::Bitcast, t_val, s.t.i32);
    let u_bits = s.m.cast(done_bb, Cast::Bitcast, u_val, s.t.i32);
    let v_bits = s.m.cast(done_bb, Cast::Bitcast, v_val, s.t.i32);

    // Store 7 dwords at byte offset `tid * 28` (two rawBufferStore.i32 calls: 4 + 3).
    let k28 = s.m.i32(28);
    let k16 = s.m.i32(16);
    let base = s.m.bin(done_bb, Bin::Mul, tid, k28);
    let base2 = s.m.bin(done_bb, Bin::Add, base, k16);
    let iu = s.m.undef(s.t.i32);
    let align = s.m.i32(4);
    let m4 = s.m.i8(0xF);
    let m3 = s.m.i8(0x7);

    s.op(
        done_bb,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[out, base, iu, status, t_bits, u_bits, v_bits, m4, align],
    );
    s.op(
        done_bb,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[out, base2, iu, inst_id, prim_idx, ff, iu, m3, align],
    );

    s.m.terminate(done_bb, Term::Ret);
    s.finish()
}

fn make_buffer(
    device: &ID3D12Device,
    size: u64,
    heap_type: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> ID3D12Resource {
    let heap = D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain D3D12 committed buffer creation on a live test device.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
            .expect("CreateCommittedResource");
    }
    res.expect("buffer")
}

#[test]
fn rayquery_dxil_validates_and_traces_on_hardware_rt_cores() {
    let mut dxil = build_rayquery_test_shader();
    // 1. Validate with Microsoft dxil.dll (skipped only if dxil.dll not present).
    if let Ok(mut v) = validator::Validator::load(None) {
        if let Err(e) = v.validate(&mut dxil) {
            panic!("dxil.dll rejected RayQuery DXIL: {e}");
        }
    }

    // 2. Execute on live DXR 1.1 hardware (AMD RX 9060 XT under Wine/vkd3d-proton).
    let host = match Host::new(false) {
        Ok(h) => h,
        Err(why) => {
            eprintln!("skipping live DXR 1.1 GPU execution: {why}");
            return;
        }
    };
    let mut opts5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: plain feature query on a live device.
    let ok = unsafe {
        host.device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, (&raw mut opts5).cast(), size_of_val(&opts5) as u32)
            .is_ok()
    };
    if !ok || opts5.RaytracingTier.0 < D3D12_RAYTRACING_TIER_1_1.0 {
        eprintln!("skipping: adapter does not support DXR 1.1 (tier={})", opts5.RaytracingTier.0);
        return;
    }
    let dev5: ID3D12Device5 = host.device.cast().expect("ID3D12Device5");

    // 2 triangles:
    // Prim 0: (0,0,2), (1,0,2), (0,1,2) -> ray (0.25, 0.25, 0) +Z hits at t=2.0, u=0.25, v=0.25
    // Prim 1: (0,0,4), (2,0,4), (0,2,4) -> ray (0.75, 0.75, 0) +Z misses Prim 0, hits Prim 1 at t=4.0
    let verts: [[f32; 3]; 6] = [
        [0.0, 0.0, 2.0],
        [1.0, 0.0, 2.0],
        [0.0, 1.0, 2.0],
        [0.0, 0.0, 4.0],
        [2.0, 0.0, 4.0],
        [0.0, 2.0, 4.0],
    ];
    let vb = make_buffer(
        &host.device,
        size_of_val(&verts) as u64,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    );
    // SAFETY: mapped upload buffer.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        vb.Map(0, None, Some(&mut ptr)).expect("map vb");
        std::ptr::copy_nonoverlapping(verts.as_ptr().cast::<u8>(), ptr.cast::<u8>(), size_of_val(&verts));
        vb.Unmap(0, None);
    }

    // Build BLAS prebuild info.
    let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: 0,
                IndexFormat: DXGI_FORMAT_UNKNOWN,
                VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                IndexCount: 0,
                VertexCount: 6,
                IndexBuffer: 0,
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    // SAFETY: live buffer.
                    StartAddress: unsafe { vb.GetGPUVirtualAddress() },
                    StrideInBytes: 12,
                },
            },
        },
    };
    let blas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 1,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: &geom,
        },
    };
    let mut blas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid prebuild query.
    unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&blas_inputs, &mut blas_info) };

    let blas_buf = make_buffer(
        &host.device,
        blas_info.ResultDataMaxSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    );
    let blas_scratch = make_buffer(
        &host.device,
        blas_info.ScratchDataSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    );

    // 2 instances in TLAS: 0x1111 at origin, 0x2222 translated +10 on X.
    // SAFETY: live BLAS buffer.
    let blas_gpu = unsafe { blas_buf.GetGPUVirtualAddress() };
    let instances: [D3D12_RAYTRACING_INSTANCE_DESC; 2] = [
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x1111 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_gpu,
        },
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 10.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x2222 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_gpu,
        },
    ];
    let inst_buf = make_buffer(
        &host.device,
        size_of_val(&instances) as u64,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    );
    // SAFETY: mapped upload buffer.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        inst_buf.Map(0, None, Some(&mut ptr)).expect("map inst");
        std::ptr::copy_nonoverlapping(instances.as_ptr().cast::<u8>(), ptr.cast::<u8>(), size_of_val(&instances));
        inst_buf.Unmap(0, None);
    }

    let tlas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD,
        NumDescs: 2,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            // SAFETY: live upload buffer.
            InstanceDescs: unsafe { inst_buf.GetGPUVirtualAddress() },
        },
    };
    let mut tlas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid prebuild query.
    unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&tlas_inputs, &mut tlas_info) };

    let tlas_buf = make_buffer(
        &host.device,
        tlas_info.ResultDataMaxSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    );
    let tlas_scratch = make_buffer(
        &host.device,
        tlas_info.ScratchDataSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    );

    // Output UAV + readback buffer (4 lanes * 7 dwords = 112 bytes).
    let out_buf = make_buffer(
        &host.device,
        256,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    );
    let rb_buf = make_buffer(
        &host.device,
        256,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );

    // Root signature: param 0 = Root SRV t<SLOT_TLAS>, space 1; param 1 = Root UAV u0, space 1.
    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: u32::from(SLOT_TLAS),
                    RegisterSpace: ROOT_CBV_SPACE,
                },
            },
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: 0,
                    RegisterSpace: ROOT_CBV_SPACE,
                },
            },
        },
    ];
    let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        ..Default::default()
    };
    let mut blob = None;
    let mut err_blob = None;
    // SAFETY: valid root signature description.
    unsafe {
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, Some(&mut err_blob))
            .expect("serialize root sig");
    }
    let blob = blob.expect("rs blob");
    // SAFETY: serialized blob bytes.
    let rs_bytes = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) };
    // SAFETY: live device.
    let root_sig: ID3D12RootSignature = unsafe { host.device.CreateRootSignature(0, rs_bytes).expect("CreateRootSignature") };

    let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: dxil.as_ptr().cast(),
            BytecodeLength: dxil.len(),
        },
        ..Default::default()
    };
    // SAFETY: validated DXIL compute shader and matching root signature.
    let pso: ID3D12PipelineState = unsafe { host.device.CreateComputePipelineState(&pso_desc).expect("CreateComputePipelineState") };
    // SAFETY: release ManuallyDrop ref.
    let _ = std::mem::ManuallyDrop::into_inner(pso_desc.pRootSignature);

    // Record BLAS build -> UAV barrier -> TLAS build -> UAV barrier -> Dispatch(1,1,1) -> Copy to readback.
    // SAFETY: plain D3D12 command queue, allocator, list, and fence.
    unsafe {
        let queue: ID3D12CommandQueue = host
            .device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .expect("queue");
        let alloc: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("alloc");
        let list: ID3D12GraphicsCommandList4 = host
            .device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, Some(&pso))
            .expect("list4");

        let blas_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_buf.GetGPUVirtualAddress(),
            Inputs: blas_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: blas_scratch.GetGPUVirtualAddress(),
        };
        list.BuildRaytracingAccelerationStructure(&blas_desc, None);

        let uav_barrier = |res: &ID3D12Resource| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::transmute_copy(res),
                }),
            },
        };
        list.ResourceBarrier(&[uav_barrier(&blas_buf)]);

        let tlas_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: tlas_buf.GetGPUVirtualAddress(),
            Inputs: tlas_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: tlas_scratch.GetGPUVirtualAddress(),
        };
        list.BuildRaytracingAccelerationStructure(&tlas_desc, None);
        list.ResourceBarrier(&[uav_barrier(&tlas_buf)]);

        list.SetComputeRootSignature(&root_sig);
        list.SetComputeRootShaderResourceView(0, tlas_buf.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(1, out_buf.GetGPUVirtualAddress());
        list.Dispatch(1, 1, 1);

        let to_src = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&out_buf),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        };
        list.ResourceBarrier(&[to_src]);
        list.CopyBufferRegion(&rb_buf, 0, &out_buf, 0, 112);
        list.Close().expect("close");

        let cl: ID3D12CommandList = list.cast().expect("cast");
        queue.ExecuteCommandLists(&[Some(cl)]);
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
        queue.Signal(&fence, 1).expect("signal");
        if fence.GetCompletedValue() < 1 {
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).expect("wait");
        }

        let mut ptr = std::ptr::null_mut();
        rb_buf.Map(0, None, Some(&mut ptr)).expect("map rb");
        let words = std::slice::from_raw_parts(ptr.cast::<u32>(), 28);
        let lane = |i: usize| -> (u32, f32, f32, f32, u32, u32, u32) {
            let b = i * 7;
            (
                words[b],
                f32::from_bits(words[b + 1]),
                f32::from_bits(words[b + 2]),
                f32::from_bits(words[b + 3]),
                words[b + 4],
                words[b + 5],
                words[b + 6],
            )
        };

        // Lane 0: Instance 0x1111, Prim 0, t = 2.0, bary = (0.25, 0.25)
        let l0 = lane(0);
        assert_eq!(l0.0, 1, "lane 0 must hit triangle: {l0:?}");
        assert!((l0.1 - 2.0).abs() < 1e-4, "lane 0 t: {l0:?}");
        assert!((l0.2 - 0.25).abs() < 1e-4 && (l0.3 - 0.25).abs() < 1e-4, "lane 0 bary: {l0:?}");
        assert_eq!((l0.4, l0.5), (0x1111, 0), "lane 0 inst/prim: {l0:?}");
        let ref_ray = crate::bvh::Ray::new([0.25, 0.25, 0.0], [0.0, 0.0, 1.0], 100.0);
        let ref_tri = crate::bvh::triangle(&[verts[0], verts[1], verts[2]], 1, 2, &ref_ray);
        let ref_ff = ref_tri[1] > 0.0;
        let got_ff = l0.6 != 0;
        eprintln!("FRONT_FACE PARITY: dxr_got_ff={got_ff} bvh_ref_det={} bvh_ref_ff={ref_ff}", ref_tri[1]);
        assert_eq!(got_ff, ref_ff, "DXR FrontFace vs bvh::triangle(det > 0) mismatch!");

        // Lane 1: Instance 0x2222 (+10 X), Prim 0, t = 2.0, bary = (0.25, 0.25)
        let l1 = lane(1);
        assert_eq!(l1.0, 1, "lane 1 must hit triangle: {l1:?}");
        assert!((l1.1 - 2.0).abs() < 1e-4, "lane 1 t: {l1:?}");
        assert!((l1.2 - 0.25).abs() < 1e-4 && (l1.3 - 0.25).abs() < 1e-4, "lane 1 bary: {l1:?}");
        assert_eq!((l1.4, l1.5), (0x2222, 0), "lane 1 inst/prim: {l1:?}");

        // Lane 2: Instance 0x1111, Prim 1, t = 4.0, bary = (0.375, 0.375)
        let l2 = lane(2);
        assert_eq!(l2.0, 1, "lane 2 must hit triangle: {l2:?}");
        assert!((l2.1 - 4.0).abs() < 1e-4, "lane 2 t: {l2:?}");
        assert!((l2.2 - 0.375).abs() < 1e-4 && (l2.3 - 0.375).abs() < 1e-4, "lane 2 bary: {l2:?}");
        assert_eq!((l2.4, l2.5), (0x1111, 1), "lane 2 inst/prim: {l2:?}");

        // Lane 3: Miss
        let l3 = lane(3);
        assert_eq!(l3.0, 0, "lane 3 must miss: {l3:?}");

        rb_buf.Unmap(0, None);
    }
}

/// Emits a 4-lane compute shader using `RAY_FLAG_NONE` + `Proceed()` candidate-triangle
/// filtering: rejects `InstanceID == 0x1111 && PrimitiveIndex == 0` (simulating an
/// alpha-cutout hole) and commits all other non-opaque triangle hits via
/// `CommitNonOpaqueTriangleHit()`.
fn build_non_opaque_proceed_test_shader() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([4, 1, 1]);
    let entry = s.entry;

    let tlas = s.root_rtas_handle(SLOT_TLAS);
    let out = s.root_uav_handle(0);

    let zero = s.m.i32(0);
    let tid = s.op(entry, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[zero]);

    let k1 = s.m.i32(1);
    let k2 = s.m.i32(2);
    let k3 = s.m.i32(3);
    let is1 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k1);
    let is2 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k2);
    let is3 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k3);

    let f0 = s.m.f32(0.0f32.to_bits());
    let f1 = s.m.f32(1.0f32.to_bits());
    let f025 = s.m.f32(0.25f32.to_bits());
    let f075 = s.m.f32(0.75f32.to_bits());
    let f1025 = s.m.f32(10.25f32.to_bits());
    let fm5 = s.m.f32((-5.0f32).to_bits());
    let f001 = s.m.f32(0.01f32.to_bits());
    let f100 = s.m.f32(100.0f32.to_bits());

    let ox = s.m.select(entry, is1, f1025, f025);
    let ox = s.m.select(entry, is2, f075, ox);
    let ox = s.m.select(entry, is3, fm5, ox);

    let oy = s.m.select(entry, is2, f075, f025);
    let oy = s.m.select(entry, is3, fm5, oy);

    let rq = s.allocate_ray_query(entry, ray_flags::NONE);
    let rf = s.m.i32(ray_flags::NONE);
    let mask = s.m.i32(0xFF);
    s.ray_query_trace_inline(entry, rq, tlas, rf, mask, [ox, oy, f0], f001, [f0, f0, f1], f100);

    let loop_bb = s.m.new_block();
    let cand_bb = s.m.new_block();
    let commit_bb = s.m.new_block();
    let done_bb = s.m.new_block();
    s.m.terminate(entry, Term::Br(loop_bb));

    let more = s.ray_query_proceed(loop_bb, rq);
    s.m.terminate(loop_bb, Term::CondBr(more, cand_bb, done_bb));

    // Candidate triangle filter: reject (InstanceID == 0x1111 && PrimitiveIndex == 0).
    let ctype = s.ray_query_candidate_type(cand_bb, rq);
    let is_tri = s.m.cmp(cand_bb, super::bitcode::pred::EQ, ctype, zero);
    let c_inst = s.ray_query_candidate_instance_id(cand_bb, rq);
    let c_prim = s.ray_query_candidate_primitive_index(cand_bb, rq);
    let k1111 = s.m.i32(0x1111);
    let is_1111 = s.m.cmp(cand_bb, super::bitcode::pred::EQ, c_inst, k1111);
    let is_prim0 = s.m.cmp(cand_bb, super::bitcode::pred::EQ, c_prim, zero);
    let is_hole = s.m.bin(cand_bb, Bin::And, is_1111, is_prim0);
    let true_v = s.m.bool(true);
    let keep = s.m.bin(cand_bb, Bin::Xor, is_hole, true_v);
    let do_commit = s.m.bin(cand_bb, Bin::And, is_tri, keep);
    s.m.terminate(cand_bb, Term::CondBr(do_commit, commit_bb, loop_bb));

    s.ray_query_commit_non_opaque_triangle(commit_bb, rq);
    s.m.terminate(commit_bb, Term::Br(loop_bb));

    let status = s.ray_query_committed_status(done_bb, rq);
    let t_val = s.ray_query_committed_t(done_bb, rq);
    let [u_val, v_val] = s.ray_query_committed_barycentrics(done_bb, rq);
    let inst_id = s.ray_query_committed_instance_id(done_bb, rq);
    let prim_idx = s.ray_query_committed_primitive_index(done_bb, rq);
    let ff_i1 = s.ray_query_committed_front_face(done_bb, rq);
    let ff = s.m.cast(done_bb, Cast::ZExt, ff_i1, s.t.i32);

    let t_bits = s.m.cast(done_bb, Cast::Bitcast, t_val, s.t.i32);
    let u_bits = s.m.cast(done_bb, Cast::Bitcast, u_val, s.t.i32);
    let v_bits = s.m.cast(done_bb, Cast::Bitcast, v_val, s.t.i32);

    let k28 = s.m.i32(28);
    let k16 = s.m.i32(16);
    let base = s.m.bin(done_bb, Bin::Mul, tid, k28);
    let base2 = s.m.bin(done_bb, Bin::Add, base, k16);
    let iu = s.m.undef(s.t.i32);
    let align = s.m.i32(4);
    let m4 = s.m.i8(0xF);
    let m3 = s.m.i8(0x7);

    s.op(
        done_bb,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[out, base, iu, status, t_bits, u_bits, v_bits, m4, align],
    );
    s.op(
        done_bb,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[out, base2, iu, inst_id, prim_idx, ff, iu, m3, align],
    );

    s.m.terminate(done_bb, Term::Ret);
    s.finish()
}

#[test]
fn rayquery_non_opaque_proceed_commits_through_alpha_hole() {
    let mut dxil = build_non_opaque_proceed_test_shader();
    if let Ok(mut v) = validator::Validator::load(None) {
        if let Err(e) = v.validate(&mut dxil) {
            panic!("dxil.dll rejected non-opaque RayQuery::Proceed() DXIL: {e}");
        }
    }

    let host = match Host::new(false) {
        Ok(h) => h,
        Err(why) => {
            eprintln!("skipping live DXR 1.1 GPU execution: {why}");
            return;
        }
    };
    let mut opts5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: plain feature query on a live device.
    let ok = unsafe {
        host.device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, (&raw mut opts5).cast(), size_of_val(&opts5) as u32)
            .is_ok()
    };
    if !ok || opts5.RaytracingTier.0 < D3D12_RAYTRACING_TIER_1_1.0 {
        return;
    }
    let dev5: ID3D12Device5 = host.device.cast().expect("ID3D12Device5");

    let verts: [[f32; 3]; 6] = [
        [0.0, 0.0, 2.0],
        [1.0, 0.0, 2.0],
        [0.0, 1.0, 2.0],
        [0.0, 0.0, 4.0],
        [2.0, 0.0, 4.0],
        [0.0, 2.0, 4.0],
    ];
    let vb = make_buffer(
        &host.device,
        size_of_val(&verts) as u64,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    );
    // SAFETY: mapped upload buffer.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        vb.Map(0, None, Some(&mut ptr)).expect("map vb");
        std::ptr::copy_nonoverlapping(verts.as_ptr().cast::<u8>(), ptr.cast::<u8>(), size_of_val(&verts));
        vb.Unmap(0, None);
    }

    // Non-opaque geometry so `Proceed()` yields CANDIDATE_NON_OPAQUE_TRIANGLE.
    let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_NONE,
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: 0,
                IndexFormat: DXGI_FORMAT_UNKNOWN,
                VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                IndexCount: 0,
                VertexCount: 6,
                IndexBuffer: 0,
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    // SAFETY: live buffer.
                    StartAddress: unsafe { vb.GetGPUVirtualAddress() },
                    StrideInBytes: 12,
                },
            },
        },
    };
    let blas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 1,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: &geom,
        },
    };
    let mut blas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid prebuild query.
    unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&blas_inputs, &mut blas_info) };

    let blas_buf = make_buffer(
        &host.device,
        blas_info.ResultDataMaxSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    );
    let blas_scratch = make_buffer(
        &host.device,
        blas_info.ScratchDataSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: live BLAS buffer.
    let blas_gpu = unsafe { blas_buf.GetGPUVirtualAddress() };
    let instances: [D3D12_RAYTRACING_INSTANCE_DESC; 2] = [
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x1111 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_gpu,
        },
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 10.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x2222 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_gpu,
        },
    ];
    let inst_buf = make_buffer(
        &host.device,
        size_of_val(&instances) as u64,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    );
    // SAFETY: mapped upload buffer.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        inst_buf.Map(0, None, Some(&mut ptr)).expect("map inst");
        std::ptr::copy_nonoverlapping(instances.as_ptr().cast::<u8>(), ptr.cast::<u8>(), size_of_val(&instances));
        inst_buf.Unmap(0, None);
    }

    let tlas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 2,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            // SAFETY: live instance buffer.
            InstanceDescs: unsafe { inst_buf.GetGPUVirtualAddress() },
        },
    };
    let mut tlas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid prebuild query.
    unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&tlas_inputs, &mut tlas_info) };

    let tlas_buf = make_buffer(
        &host.device,
        tlas_info.ResultDataMaxSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    );
    let tlas_scratch = make_buffer(
        &host.device,
        tlas_info.ScratchDataSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    );
    let out_buf = make_buffer(
        &host.device,
        112,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    );
    let rb_buf = make_buffer(
        &host.device,
        112,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );

    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: u32::from(SLOT_TLAS),
                    RegisterSpace: ROOT_CBV_SPACE,
                },
            },
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: 0,
                    RegisterSpace: ROOT_CBV_SPACE,
                },
            },
        },
    ];
    let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        ..Default::default()
    };
    let mut rs_blob = None;
    let mut rs_err = None;
    // SAFETY: valid root signature serialization and D3D12 dispatch on live test device.
    unsafe {
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, Some(&mut rs_err))
            .expect("serialize rs");
        let rs_blob = rs_blob.unwrap();
        let rs_bytes = std::slice::from_raw_parts(rs_blob.GetBufferPointer().cast::<u8>(), rs_blob.GetBufferSize());
        let root_sig: ID3D12RootSignature = host.device.CreateRootSignature(0, rs_bytes).expect("CreateRootSignature");
        let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: dxil.as_ptr().cast(),
                BytecodeLength: dxil.len(),
            },
            ..Default::default()
        };
        let pso: ID3D12PipelineState = host.device.CreateComputePipelineState(&pso_desc).expect("CreateComputePipelineState");
        let queue: ID3D12CommandQueue = host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        }).expect("CreateCommandQueue");
        let alloc: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("alloc");
        let list: ID3D12GraphicsCommandList4 = host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, Some(&pso)).expect("list");
        let uav_barrier = |res: &ID3D12Resource| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::transmute_copy(res),
                }),
            },
        };
        let blas_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_buf.GetGPUVirtualAddress(),
            Inputs: blas_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: blas_scratch.GetGPUVirtualAddress(),
        };
        list.BuildRaytracingAccelerationStructure(&blas_desc, None);
        list.ResourceBarrier(&[uav_barrier(&blas_buf)]);
        let tlas_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: tlas_buf.GetGPUVirtualAddress(),
            Inputs: tlas_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: tlas_scratch.GetGPUVirtualAddress(),
        };
        list.BuildRaytracingAccelerationStructure(&tlas_desc, None);
        list.ResourceBarrier(&[uav_barrier(&tlas_buf)]);

        list.SetComputeRootSignature(&root_sig);
        list.SetComputeRootShaderResourceView(0, tlas_buf.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(1, out_buf.GetGPUVirtualAddress());
        list.Dispatch(1, 1, 1);

        let to_src = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&out_buf),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        };
        list.ResourceBarrier(&[to_src]);
        list.CopyBufferRegion(&rb_buf, 0, &out_buf, 0, 112);
        list.Close().expect("close");

        let cl: ID3D12CommandList = list.cast().expect("cast");
        queue.ExecuteCommandLists(&[Some(cl)]);
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
        queue.Signal(&fence, 1).expect("signal");
        if fence.GetCompletedValue() < 1 {
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).expect("wait");
        }

        let mut ptr = std::ptr::null_mut();
        rb_buf.Map(0, None, Some(&mut ptr)).expect("map rb");
        let words = std::slice::from_raw_parts(ptr.cast::<u32>(), 28);
        let lane = |i: usize| -> (u32, f32, f32, f32, u32, u32, u32) {
            let b = i * 7;
            (
                words[b],
                f32::from_bits(words[b + 1]),
                f32::from_bits(words[b + 2]),
                f32::from_bits(words[b + 3]),
                words[b + 4],
                words[b + 5],
                words[b + 6],
            )
        };

        // Lane 0: Prim 0 (z=2.0) was rejected as an alpha-hole -> MUST pass through and commit Prim 1 (z=4.0)!
        let l0 = lane(0);
        assert_eq!(l0.0, 1, "lane 0 must hit Prim 1 behind rejected Prim 0: {l0:?}");
        assert!((l0.1 - 4.0).abs() < 1e-4, "lane 0 t must be 4.0 (passed through Prim 0): {l0:?}");
        assert_eq!((l0.4, l0.5), (0x1111, 1), "lane 0 inst/prim must be (0x1111, 1): {l0:?}");

        // Lane 1: Instance 0x2222 Prim 0 is NOT a hole -> commits Prim 0 at z=2.0!
        let l1 = lane(1);
        assert_eq!(l1.0, 1, "lane 1 must hit Prim 0: {l1:?}");
        assert!((l1.1 - 2.0).abs() < 1e-4, "lane 1 t: {l1:?}");
        assert_eq!((l1.4, l1.5), (0x2222, 0), "lane 1 inst/prim: {l1:?}");

        // Lane 3: Miss
        let l3 = lane(3);
        assert_eq!(l3.0, 0, "lane 3 must miss: {l3:?}");

        rb_buf.Unmap(0, None);
    }
}

/// Emits a 4-lane compute shader exercising `RayQuery` + `InlineAHS` + loop-carried
/// `AhsPayload` + `InstanceInclusionMask = 0xA0` + `RAY_FLAG_CULL_BACK_FACING_TRIANGLES`
/// against a 2-geometry `OPAQUE_SPLIT` BLAS (Geom 0 = `OPAQUE`, Geom 1 = `NONE`).
///
/// Writes 4 dwords per lane into root UAV `u0, space 1`:
/// `[status, committed_t_bits, committed_inst_id, payload_min_non_opaque_t_bits]`.
fn build_rayquery_ahs_payload_mask_cull_shader() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([4, 1, 1]);
    let entry = s.entry;

    let tlas = s.root_rtas_handle(SLOT_TLAS);
    let out = s.root_uav_handle(0);

    let zero = s.m.i32(0);
    let tid = s.op(entry, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[zero]);
    let k1 = s.m.i32(1);
    let k2 = s.m.i32(2);
    let k3 = s.m.i32(3);
    let is1 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k1);
    let is2 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k2);
    let is3 = s.m.cmp(entry, super::bitcode::pred::EQ, tid, k3);

    let f0 = s.m.f32(0.0f32.to_bits());
    let f1 = s.m.f32(1.0f32.to_bits());
    let f025 = s.m.f32(0.25f32.to_bits());
    let f1025 = s.m.f32(10.25f32.to_bits());
    let f2025 = s.m.f32(20.25f32.to_bits());
    let fm5 = s.m.f32((-5.0f32).to_bits());
    let f001 = s.m.f32(0.01f32.to_bits());
    let f100 = s.m.f32(100.0f32.to_bits());
    let f10000_bits = s.m.i32(10000.0f32.to_bits());

    // lane 0: (0.25, 0.25, 0)  -> Inst 0 (mask=0x80): non-opaque z=2.0 (rejected, saved in payload) + opaque z=4.0 (committed)
    // lane 1: (10.25, 0.25, 0) -> Inst 1 (mask=0x40): masked out by 0xA0 -> miss, payload stays 10000.0
    // lane 2: (20.25, 0.25, 0) -> Inst 2 (mask=0xA0): back-facing opaque z=2.0 (culled) + front-facing opaque z=4.0 (committed)
    // lane 3: (-5.0, -5.0, 0)  -> miss, payload stays 10000.0
    let ox = s.m.select(entry, is1, f1025, f025);
    let ox = s.m.select(entry, is2, f2025, ox);
    let ox = s.m.select(entry, is3, fm5, ox);
    let oy = s.m.select(entry, is3, fm5, f025);

    let flags = ray_flags::CULL_BACK_FACING_TRIANGLES;
    let rq = s.allocate_ray_query(entry, flags);
    let rf = s.m.i32(flags);
    let mask = s.m.i32(0xA0);
    s.ray_query_trace_inline(entry, rq, tlas, rf, mask, [ox, oy, f0], f001, [f0, f0, f1], f100);

    let loop_bb = s.m.new_block();
    let cand_bb = s.m.new_block();
    let ahs_bb = s.m.new_block();
    let done_bb = s.m.new_block();
    s.m.terminate(entry, Term::Br(loop_bb));

    let payload_phi = s.m.phi(loop_bb, s.t.i32);
    let more = s.ray_query_proceed(loop_bb, rq);
    s.m.terminate(loop_bb, Term::CondBr(more, cand_bb, done_bb));

    let ctype = s.ray_query_candidate_type(cand_bb, rq);
    let is_tri = s.m.cmp(cand_bb, super::bitcode::pred::EQ, ctype, zero);
    s.m.terminate(cand_bb, Term::CondBr(is_tri, ahs_bb, loop_bb));

    // InlineAHS: record `min(payload, CandidateRayT)` and reject (transparent glass/water).
    let cand_t = s.ray_query_candidate_t(ahs_bb, rq);
    let prev_t = s.m.cast(ahs_bb, Cast::Bitcast, payload_phi, s.t.f32);
    let closer = s.m.cmp(ahs_bb, super::bitcode::pred::OLT, cand_t, prev_t);
    let min_t = s.m.select(ahs_bb, closer, cand_t, prev_t);
    let next_payload = s.m.cast(ahs_bb, Cast::Bitcast, min_t, s.t.i32);
    s.m.terminate(ahs_bb, Term::Br(loop_bb));

    s.m.set_phi(
        payload_phi,
        vec![(f10000_bits, entry), (payload_phi, cand_bb), (next_payload, ahs_bb)],
    );

    let status = s.ray_query_committed_status(done_bb, rq);
    let t_val = s.ray_query_committed_t(done_bb, rq);
    let t_bits = s.m.cast(done_bb, Cast::Bitcast, t_val, s.t.i32);
    let inst_id = s.ray_query_committed_instance_id(done_bb, rq);

    let k16 = s.m.i32(16);
    let base = s.m.bin(done_bb, Bin::Mul, tid, k16);
    let iu = s.m.undef(s.t.i32);
    let align = s.m.i32(4);
    let m4 = s.m.i8(0xF);
    s.op(
        done_bb,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[out, base, iu, status, t_bits, inst_id, payload_phi, m4, align],
    );
    s.m.terminate(done_bb, Term::Ret);
    s.finish()
}

/// GPU differential parity test on live DXR 1.1 hardware: verifies 2-geometry
/// `OPAQUE_SPLIT` BLAS + `InlineAHS` loop-carried `AhsPayload` + `InstanceInclusionMask`
/// (`0xA0`) + `RAY_FLAG_CULL_BACK_FACING_TRIANGLES` (`0x10`).
#[test]
fn ray_query_ahs_payload_mask_and_cull_parity() {
    let mut dxil = build_rayquery_ahs_payload_mask_cull_shader();
    if let Ok(mut v) = validator::Validator::load(None) {
        if let Err(e) = v.validate(&mut dxil) {
            panic!("DXIL validation failed for AHS payload/mask/cull shader: {e}");
        }
    }
    let host = match Host::new(false) {
        Ok(h) => h,
        Err(why) => {
            eprintln!("skipping GPU test: {why}");
            return;
        }
    };
    let mut opts5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: valid D3D12 CheckFeatureSupport query.
    unsafe {
        if host
            .device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS5,
                (&mut opts5 as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS5).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS5>() as u32,
            )
            .is_err()
            || opts5.RaytracingTier.0 < D3D12_RAYTRACING_TIER_1_1.0
        {
            eprintln!("skipping GPU test: DXR 1.1 not supported");
            return;
        }
    }
    let dev5: ID3D12Device5 = host.device.cast().expect("ID3D12Device5");
    let upload_slice = |buf: &ID3D12Resource, bytes: &[u8]| {
        // SAFETY: mapped upload buffer.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            buf.Map(0, None, Some(&mut ptr)).expect("map upload");
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            buf.Unmap(0, None);
        }
    };

    // BLAS A (Inst 0 & Inst 1): Geom 0 = OPAQUE front-facing wall at z=4.0,
    // Geom 1 = NONE non-opaque glass at z=2.0.
    // Front-facing for ray +Z in DXR default CCW-front: (0,0)->(0,2)->(2,0) has cross=(0,0,-4) -> dot(ray,+Z)<0 -> front!
    let v_opaque_a: [[f32; 3]; 3] = [[0.0, 0.0, 4.0], [0.0, 2.0, 4.0], [2.0, 0.0, 4.0]];
    let v_nonopq_a: [[f32; 3]; 3] = [[0.0, 0.0, 2.0], [0.0, 2.0, 2.0], [2.0, 0.0, 2.0]];
    // BLAS B (Inst 2): back-facing opaque triangle at z=2.0 (swapped winding) + front-facing opaque wall at z=4.0.
    let v_opaque_b: [[f32; 3]; 6] = [
        [0.0, 0.0, 2.0], [2.0, 0.0, 2.0], [0.0, 2.0, 2.0], // back-facing
        [0.0, 0.0, 4.0], [0.0, 2.0, 4.0], [2.0, 0.0, 4.0], // front-facing
    ];

    let vb_op_a = make_buffer(&host.device, 36, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    let vb_no_a = make_buffer(&host.device, 36, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    let vb_op_b = make_buffer(&host.device, 72, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    // SAFETY: plain POD slices cast to bytes for upload.
    unsafe {
        upload_slice(&vb_op_a, std::slice::from_raw_parts(v_opaque_a.as_ptr().cast(), std::mem::size_of_val(&v_opaque_a)));
        upload_slice(&vb_no_a, std::slice::from_raw_parts(v_nonopq_a.as_ptr().cast(), std::mem::size_of_val(&v_nonopq_a)));
        upload_slice(&vb_op_b, std::slice::from_raw_parts(v_opaque_b.as_ptr().cast(), std::mem::size_of_val(&v_opaque_b)));
    }

    let geoms_a = [
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    VertexCount: 3,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        // SAFETY: valid GPU virtual address of upload buffer.
                        StartAddress: unsafe { vb_op_a.GetGPUVirtualAddress() },
                        StrideInBytes: 12,
                    },
                    ..Default::default()
                },
            },
        },
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_NONE,
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    VertexCount: 3,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        // SAFETY: valid GPU virtual address of upload buffer.
                        StartAddress: unsafe { vb_no_a.GetGPUVirtualAddress() },
                        StrideInBytes: 12,
                    },
                    ..Default::default()
                },
            },
        },
    ];
    let geom_b = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                VertexCount: 6,
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    // SAFETY: valid GPU virtual address of upload buffer.
                    StartAddress: unsafe { vb_op_b.GetGPUVirtualAddress() },
                    StrideInBytes: 12,
                },
                ..Default::default()
            },
        },
    };
    let blas_a_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 2,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: geoms_a.as_ptr(),
        },
    };
    let blas_b_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 1,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: &geom_b,
        },
    };
    let mut blas_a_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    let mut blas_b_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid prebuild queries on DXR 1.1 device.
    unsafe {
        dev5.GetRaytracingAccelerationStructurePrebuildInfo(&blas_a_inputs, &mut blas_a_info);
        dev5.GetRaytracingAccelerationStructurePrebuildInfo(&blas_b_inputs, &mut blas_b_info);
    }
    let blas_a_buf = make_buffer(&host.device, blas_a_info.ResultDataMaxSizeInBytes.max(256), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE);
    let blas_a_scr = make_buffer(&host.device, blas_a_info.ScratchDataSizeInBytes.max(256), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
    let blas_b_buf = make_buffer(&host.device, blas_b_info.ResultDataMaxSizeInBytes.max(256), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE);
    let blas_b_scr = make_buffer(&host.device, blas_b_info.ScratchDataSizeInBytes.max(256), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);

    // SAFETY: valid GPU virtual addresses of BLAS buffers.
    let (blas_a_va, blas_b_va) = unsafe { (blas_a_buf.GetGPUVirtualAddress(), blas_b_buf.GetGPUVirtualAddress()) };
    let instances = [
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x1111 | (0x80u32 << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_a_va,
        },
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 10.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x2222 | (0x40u32 << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_a_va,
        },
        D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 20.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x3333 | (0xA0u32 << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_b_va,
        },
    ];
    let inst_buf = make_buffer(&host.device, std::mem::size_of_val(&instances) as u64, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    // SAFETY: plain POD instance slice cast to bytes for upload.
    unsafe {
        upload_slice(&inst_buf, std::slice::from_raw_parts(instances.as_ptr().cast(), std::mem::size_of_val(&instances)));
    }
    let tlas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 3,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            // SAFETY: valid GPU virtual address of instance buffer.
            InstanceDescs: unsafe { inst_buf.GetGPUVirtualAddress() },
        },
    };
    let mut tlas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid TLAS prebuild query.
    unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&tlas_inputs, &mut tlas_info); }
    let tlas_buf = make_buffer(&host.device, tlas_info.ResultDataMaxSizeInBytes.max(256), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE);
    let tlas_scr = make_buffer(&host.device, tlas_info.ScratchDataSizeInBytes.max(256), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
    let out_buf = make_buffer(&host.device, 64, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    let rb_buf = make_buffer(&host.device, 64, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);

    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: u32::from(SLOT_TLAS),
                    RegisterSpace: ROOT_CBV_SPACE,
                },
            },
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: 0,
                    RegisterSpace: ROOT_CBV_SPACE,
                },
            },
        },
    ];
    let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        ..Default::default()
    };
    let mut rs_blob = None;
    let mut rs_err = None;
    // SAFETY: valid root signature, AS builds, compute dispatch, and readback on test device.
    unsafe {
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, Some(&mut rs_err))
            .expect("serialize rs");
        let rs_blob = rs_blob.unwrap();
        let rs_bytes = std::slice::from_raw_parts(rs_blob.GetBufferPointer().cast::<u8>(), rs_blob.GetBufferSize());
        let root_sig: ID3D12RootSignature = host.device.CreateRootSignature(0, rs_bytes).expect("CreateRootSignature");
        let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: dxil.as_ptr().cast(),
                BytecodeLength: dxil.len(),
            },
            ..Default::default()
        };
        let pso: ID3D12PipelineState = host.device.CreateComputePipelineState(&pso_desc).expect("CreateComputePipelineState");
        let queue: ID3D12CommandQueue = host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        }).expect("CreateCommandQueue");
        let alloc: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("alloc");
        let list: ID3D12GraphicsCommandList4 = host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, Some(&pso)).expect("list");
        let uav_barrier = |res: &ID3D12Resource| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::transmute_copy(res),
                }),
            },
        };
        list.BuildRaytracingAccelerationStructure(&D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_a_va,
            Inputs: blas_a_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: blas_a_scr.GetGPUVirtualAddress(),
        }, None);
        list.BuildRaytracingAccelerationStructure(&D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_b_va,
            Inputs: blas_b_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: blas_b_scr.GetGPUVirtualAddress(),
        }, None);
        list.ResourceBarrier(&[uav_barrier(&blas_a_buf), uav_barrier(&blas_b_buf)]);
        list.BuildRaytracingAccelerationStructure(&D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: tlas_buf.GetGPUVirtualAddress(),
            Inputs: tlas_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: tlas_scr.GetGPUVirtualAddress(),
        }, None);
        list.ResourceBarrier(&[uav_barrier(&tlas_buf)]);

        list.SetComputeRootSignature(&root_sig);
        list.SetComputeRootShaderResourceView(0, tlas_buf.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(1, out_buf.GetGPUVirtualAddress());
        list.Dispatch(1, 1, 1);

        let to_src = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&out_buf),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        };
        list.ResourceBarrier(&[to_src]);
        list.CopyBufferRegion(&rb_buf, 0, &out_buf, 0, 64);
        list.Close().expect("close");

        let cl: ID3D12CommandList = list.cast().expect("cast");
        queue.ExecuteCommandLists(&[Some(cl)]);
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
        queue.Signal(&fence, 1).expect("signal");
        if fence.GetCompletedValue() < 1 {
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).expect("wait");
        }

        let mut ptr = std::ptr::null_mut();
        rb_buf.Map(0, None, Some(&mut ptr)).expect("map rb");
        let words = std::slice::from_raw_parts(ptr.cast::<u32>(), 16);
        let lane = |i: usize| -> (u32, f32, u32, f32) {
            let b = i * 4;
            (words[b], f32::from_bits(words[b + 1]), words[b + 2], f32::from_bits(words[b + 3]))
        };

        // Lane 0: non-opaque glass at z=2.0 saved to AhsPayload, opaque wall at z=4.0 auto-committed.
        let l0 = lane(0);
        assert_eq!(l0.0, 1, "lane 0 must commit opaque wall: {l0:?}");
        assert!((l0.1 - 4.0).abs() < 1e-4, "lane 0 committed_t must be 4.0: {l0:?}");
        assert_eq!(l0.2, 0x1111, "lane 0 inst must be 0x1111: {l0:?}");
        assert!((l0.3 - 2.0).abs() < 1e-4, "lane 0 AhsPayload must capture rejected glass at z=2.0: {l0:?}");

        // Lane 1: mask=0x40 vs ray mask=0xA0 -> MUST miss completely (no stale payload!).
        let l1 = lane(1);
        assert_eq!(l1.0, 0, "lane 1 must be masked out: {l1:?}");
        assert!((l1.3 - 10000.0).abs() < 1e-2, "lane 1 payload must remain 10000.0: {l1:?}");

        // Lane 2: back-facing opaque triangle at z=2.0 MUST be culled -> commit front-facing z=4.0.
        let l2 = lane(2);
        assert_eq!(l2.0, 1, "lane 2 must hit front-facing wall behind back-facing tri: {l2:?}");
        assert!((l2.1 - 4.0).abs() < 1e-4, "lane 2 committed_t must be 4.0: {l2:?}");
        assert_eq!(l2.2, 0x3333, "lane 2 inst must be 0x3333: {l2:?}");
        assert!((l2.3 - 10000.0).abs() < 1e-2, "lane 2 opaque hits must not run AHS: {l2:?}");

        // Lane 3: miss
        let l3 = lane(3);
        assert_eq!(l3.0, 0, "lane 3 must miss: {l3:?}");
        assert!((l3.3 - 10000.0).abs() < 1e-2, "lane 3 payload must remain 10000.0: {l3:?}");

        rb_buf.Unmap(0, None);
    }
}
