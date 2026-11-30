// Second half of `impl Lower` from lower.rs, included there with `include!`.

impl<'a> Lower<'a> {

    /// A descriptor load (`s_load_dword*` from a table or heap) whose dwords
    /// the code also reads as numbers: the console compiler computes sizes
    /// from descriptor bits (an image's width, height, depth, levels; a
    /// buffer's record count) instead of querying them. Those fields are
    /// rebuilt from the host view's dimensions in the GFX10 layout (image
    /// dword 1 bits 30-31 and dword 2 bits 0-13 width - 1, dword 2 bits
    /// 14-29 height - 1, dword 3 identity swizzle, last level at 16, type at
    /// 28, dword 4 depth or layers - 1; buffer dword 2 the record count).
    // shortcut: the base level reads 0 (the host view starts at its own
    // level 0, so sizes the code shifts by it come out right) and the other
    // dwords (addresses, formats, tiling) have no host value: reading them
    // stops the program.
    /// A load whose dwords are read as numbers: [`Self::descriptor_data_part`] for its
    /// descriptor, and where one load brings two image descriptors (`s_load_dwordx16`, used
    /// at dwords 0 and 8: the title's depth-pyramid blur pass `218_0000000f05af3a00` reads
    /// its output image's size from the second), for the second one too where its dwords
    /// are read as numbers: its own dwords from its own view (#30).
    fn descriptor_data(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        let x = self.x;
        let mut firsts: Vec<u8> = x
            .res
            .descriptors
            .iter()
            .filter(|d| d.role == Role::Resource)
            .flat_map(|d| {
                d.source.leaves().into_iter().filter_map(|l| match *l {
                    Source::Loaded { load, first } if load == site => Some(first),
                    _ => None,
                })
            })
            .collect();
        firsts.sort_unstable();
        firsts.dedup();
        let code = match inst.fields {
            Fields::Smem {
                data: Some(Operand::Scalar { code, .. }),
                ..
            } => code,
            _ => return self.descriptor_data_part(inst, site, None, &|_| true),
        };
        let second_read = inst.name() == "s_load_dwordx16"
            && firsts == [0, 8]
            && (8..16u8).any(|k| {
                inst.write(Reg::S(code + k))
                    .is_some_and(|v| self.read_as_number(v))
            });
        if !second_read {
            return self.descriptor_data_part(inst, site, None, &|_| true);
        }
        // The first descriptor's part writes every dword but the second's.
        self.descriptor_data_part(inst, site, Some(0), &|k| k < 8)?;
        self.descriptor_data_part(inst, site, Some(8), &|k| k >= 8)
    }

    /// [`Self::descriptor_data`] for one descriptor of the load: the one used at dword
    /// `part` (any where `None`), writing only the dwords `keep` takes.
    fn descriptor_data_part(
        &mut self,
        inst: &Inst,
        site: Site,
        part: Option<u8>,
        keep: &dyn Fn(u32) -> bool,
    ) -> Result<(), Why> {
        const OTHER: Why = "a descriptor's address or format read as data";
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            ..
        } = inst.fields
        else {
            return Err("a scalar memory read as data");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u32,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar memory read as data"),
        };
        // How the program uses the descriptor tells the view's kind: an image or buffer
        // instruction before a scalar buffer load, which reads any buffer.
        let x = self.x;
        let uses = |of: Site| {
            x.res
                .descriptors
                .iter()
                .filter(|d| d.role == Role::Resource)
                .filter_map(move |d| {
                    d.source.leaves().into_iter().find_map(|l| match *l {
                        Source::Loaded { load, first } if load == of => Some((d.site, first)),
                        _ => None,
                    })
                })
        };
        let by_scalar_load =
            |u: &(Site, u8)| matches!(x.p.blocks[u.0.0].insts[u.0.1].fields, Fields::Smem { .. });
        let mine = move |u: &(Site, u8)| part.is_none_or(|f| u.1 == f);
        let use_of = |of: Site| {
            uses(of)
                .filter(mine)
                .find(|u| !by_scalar_load(u))
                .or_else(|| uses(of).find(mine))
        };
        // The console compiler loads a descriptor again wherever it needs it, and for a
        // size it reads the dwords of a load that nothing uses as a descriptor (a texture
        // picked from the heap by an index held per lane: one load for its width, one for
        // its base level, one for each read of the image). Another load of as many dwords
        // from the same address reads the same descriptor, so what uses that one tells
        // this one's kind. The handle is still made from this load's own operands, which
        // hold here.
        let address = self.scalar.get(&site).copied();
        let twin = || {
            let a = address?;
            let same = |s: Site| x.p.blocks[s.0].insts[s.1].name() == inst.name();
            x.res
                .scalar
                .iter()
                .filter(|(s, b)| *s != site && *b == a && same(*s))
                .find_map(|(s, _)| use_of(*s))
        };
        let use_at = use_of(site).or_else(twin);
        // A view whose kind no use tells, but what is read of it does.
        let sized = match use_at {
            Some(_) => None,
            None => self.sized_view(inst, site, code, count),
        };
        // A buffer view's record count loaded alone: one dword at byte 8 of a
        // table entry whose used-resource record is a structured buffer (4
        // dwords, an element size above 4), from a fixed offset. Older console
        // compilers read a structured buffer's `GetDimensions` so (the title's
        // depth-pyramid builder `218_0000000f02331f00` skips its dispatch when it
        // is 0); the GDK's compiler loads the whole descriptor, which
        // `sized_view` takes. The value is the one that takes: the host view's
        // bytes over the element size, the record count in elements as the
        // console's own `GetDimensions` reads it (differential case "sizes from
        // descriptors"). The slot is the entry's: the handle shifts the address
        // by 5, and table entries are 32-byte slots.
        if use_at.is_none()
            && count == 1
            && let Some(a) = address
            && a.dynamic.is_none()
            && let Some(u) = self.used_kind(&Source::Loaded {
                load: site,
                first: 0,
            })
            && u.dwords == 4
            && matches!(u.kind, ResourceType::Srv | ResourceType::Uav)
            && u.stride > 4
            && u.stride.is_multiple_of(4)
            && a.offset == (u.table_offset_dwords + 2) * 4
        {
            let ub = if u.kind == ResourceType::Uav {
                0x1000
            } else {
                0
            };
            let src = Source::Loaded {
                load: site,
                first: 0,
            };
            let h = self.handle(site, &src, false, (11 | ub, 0))?;
            let c = self.cur;
            let i32t = self.s.t.i32;
            let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
            let mip = self.s.m.undef(i32t);
            let d = self
                .s
                .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
            let bytes = self.s.m.extract(c, d, 0);
            let k = self.s.m.i32(u.stride);
            let n = self.s.m.bin(c, Bin::UDiv, bytes, k);
            self.write(inst, Reg::S(code), n, None);
            return Ok(());
        }
        // A descriptor nothing uses as one, whose size the code reads all the same (a
        // texture picked from the heap by an index in a constant buffer, its width and
        // height turned into a texel size): the kind from its dwords and its used-resource
        // entry. Only an image whose layers or depth (dword 4) are not read: those are no 2D
        // texture's; and no buffer `sized_view` did not take (a stride of 4 or less may be a
        // typed view's component count, and the address is `view_address`'s below).
        let layers = inst
            .write(Reg::S(code + 4))
            .is_some_and(|v| self.read_as_number(v));
        let unused = if use_at.is_none() && sized.is_none() && count == 8 && !layers {
            self.unused_descriptor_kind(inst, site, code, count)
        } else {
            None
        };
        let (first, props, image, uav, used) = if let Some(kind) = unused {
            kind
        } else {
            let Some((at, first)) = use_at.or(sized.map(|_| (site, 0))) else {
                // A descriptor kept per lane in VGPRs (`Resources::lane_copied`): the code only
                // copies its dwords and compares them, lane against first lane, and every load
                // that reaches those lanes reads one address. Each dword stands in as its place
                // in the table, so the lanes compare equal as they do on the console.
                if self.x.res.lane_copied.contains(&site)
                    && let Some(a) = self.scalar.get(&site).copied()
                {
                    for k in 0..count {
                        let x = self.s.m.i32(a.offset / 4 + k);
                        self.write(inst, Reg::S(code + k as u8), x, None);
                    }
                    return Ok(());
                }
                // A sampler's descriptor: no program reads its dwords as numbers, so where one
                // meets numbers at a join the register is dead on that path (`dead`), as a
                // descriptor's address or format is.
                let sampler = self.idx.sampler_loads.contains(&site);
                if sampler {
                    self.stale.extend(inst.writes.iter().map(|w| w.1));
                    return Err("a sampler's descriptor read as data");
                }
                static WHY_STALE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let why_stale =
                    *WHY_STALE.get_or_init(|| crate::envs::var_os("VICTORY_WHY_STALE").is_some());
                // A buffer view the code only takes the address of, to walk
                // the memory behind it (a ray-tracing structure): the address
                // from the host, the other dwords have no value.
                if count <= 4
                    && let Some((lo, hi, _)) = self.view_address(site)
                {
                    for k in 0..count {
                        let reg = Reg::S(code + k as u8);
                        match k {
                            0 => self.write(inst, reg, lo, None),
                            1 => self.write(inst, reg, hi, None),
                            _ => {
                                if let Some(v) = inst.write(reg) {
                                    if why_stale {
                                        eprintln!(
                                            "WHY-STALE site1 {:#x} {} reg {:?}",
                                            inst.machine.offset,
                                            inst.name(),
                                            v
                                        );
                                    }
                                    self.vals.insert(v, Val::Missing(OTHER));
                                    self.stale.insert(v);
                                }
                            }
                        }
                    }
                    return Ok(());
                }
                // The same, of a view picked from a table or the heap at an
                // index the program computes (the ray tracer's structure, by
                // an index from a constant buffer): the address from the
                // host's table by view heap slot.
                if count <= 4
                    && let Some((lo, hi)) = self.heap_view_address(site)?
                {
                    for k in 0..count {
                        let reg = Reg::S(code + k as u8);
                        match k {
                            0 => self.write(inst, reg, lo, None),
                            1 => self.write(inst, reg, hi, None),
                            _ => {
                                if let Some(v) = inst.write(reg) {
                                    if why_stale {
                                        eprintln!(
                                            "WHY-STALE site2 {:#x} {} reg {:?}",
                                            inst.machine.offset,
                                            inst.name(),
                                            v
                                        );
                                    }
                                    self.vals.insert(v, Val::Missing(OTHER));
                                    self.stale.insert(v);
                                }
                            }
                        }
                    }
                    return Ok(());
                }
                if crate::envs::var_os("VICTORY_DESC_WHY").is_some() {
                    eprintln!(
                        "DESC-WHY {:#x} {} scalar={:?} lane_copied={}",
                        inst.machine.offset,
                        inst.name(),
                        address,
                        self.x.res.lane_copied.contains(&site)
                    );
                }
                return Err("a descriptor read only as data");
            };
            let src = Source::Loaded { load: site, first };
            let used = self.used_kind(&src);
            let ui: &Inst = &self.x.p.blocks[at.0].insts[at.1];
            let un = ui.name();
            let uav = un.contains("store")
                || un.contains("atomic")
                || used.is_some_and(|u| u.kind == ResourceType::Uav);
            let u = if uav { 0x1000 } else { 0 };
            let (props, image) = match &ui.fields {
                _ if sized.is_some_and(|image| image) => ((2 | u, 0x409), Some(2)),
                _ if sized.is_some() => ((11 | u, 0), None),
                // A ray-tracing structure in a buffer of the host: read raw.
                Fields::Image { .. } if un.starts_with("image_bvh") => ((11, 0), None),
                Fields::Image { dim, .. } => {
                    let kind = match dim {
                        0 => 1,
                        1 => 2,
                        2 => 4,
                        // A cube sampled (or sized), as the image lowering takes it
                        // (P.4: 261 programs size a cube from its descriptor).
                        3 if un.starts_with("image_sample")
                            || un.starts_with("image_gather")
                            || un == "image_get_resinfo" =>
                        {
                            5
                        }
                        4 => 6,
                        5 => 7,
                        _ => return Err("an image dimension (cube or MSAA)"),
                    };
                    ((kind | u, 0x409), Some(kind))
                }
                Fields::Buffer { idxen, format, .. } => {
                    let stride = used.map_or(0, |u| u.stride);
                    let counted = inst
                        .write(Reg::S(code + first + 2))
                        .is_some_and(|v| self.read_as_number(v));
                    let props = if un.starts_with("buffer_load_format")
                        || un.starts_with("buffer_store_format")
                    {
                        (10 | u, 0x409)
                    } else if !counted
                        && *idxen
                        && format.is_none()
                        && stride >= 4
                        && stride.is_multiple_of(4)
                    {
                        // Nothing reads the count: the query is cleaned up.
                        (12 | u, stride)
                    } else {
                        // Structured ones too: the host's views of them are raw
                        // (see `buffer`), which count bytes, and a size asked
                        // for as a structured view's is that count on AMD.
                        (11 | u, 0)
                    };
                    if used.is_some_and(|u| u.kind == ResourceType::Cbv) {
                        self.stale.extend(inst.writes.iter().map(|w| w.1));
                        return Err("a constant buffer's descriptor read as data");
                    }
                    (props, None)
                }
                // Read by scalar buffer loads alone: the raw view `smem` reads it through.
                Fields::Smem { .. } if used.is_some_and(|u| u.kind == ResourceType::Srv) => {
                    ((11, 0), None)
                }
                // A constant buffer: nothing of its descriptor is a number.
                Fields::Smem { .. } => {
                    self.stale.extend(inst.writes.iter().map(|w| w.1));
                    return Err("a constant buffer's descriptor read as data");
                }
                _ => return Err("a scalar memory read as data"),
            };
            (first, props, image, uav, used)
        };
        let src = Source::Loaded { load: site, first };
        let h = self.handle(site, &src, false, props)?;
        let c = self.cur;
        let i32t = self.s.t.i32;
        let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
        let mip = if image.is_some() && !uav {
            self.s.m.i32(0)
        } else {
            self.s.m.undef(i32t)
        };
        let d = self
            .s
            .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
        let field = |l: &mut Self, k: u32| l.s.m.extract(c, d, k);
        let words: Vec<(u32, V)> = match image {
            Some(kind) => {
                let one = self.s.m.i32(1);
                let w = field(self, 0);
                let raw_w = w;
                let (height, depth) = match kind {
                    1 => (one, one),
                    2 => (field(self, 1), one),
                    // A cube: its DEPTH field counts cubes less one (RADV:
                    // layers / 6 - 1), one cube here.
                    5 => (field(self, 1), one),
                    6 => (one, field(self, 1)),
                    _ => (field(self, 1), field(self, 2)),
                };
                let levels = if uav { one } else { field(self, 3) };
                let less = |l: &mut Self, x: V| l.s.m.bin(c, Bin::Sub, x, one);
                let (w, height, depth, levels) = (
                    less(self, w),
                    less(self, height),
                    less(self, depth),
                    less(self, levels),
                );
                let k = |l: &mut Self, v: u32| l.s.m.i32(v);
                let (k30, k2, k14, k16, mask) = (
                    k(self, 30),
                    k(self, 2),
                    k(self, 14),
                    k(self, 16),
                    k(self, 0x3FFF),
                );
                let d1 = self.s.m.bin(c, Bin::Shl, w, k30);
                let hi = self.s.m.bin(c, Bin::LShr, w, k2);
                let hi = self.s.m.bin(c, Bin::And, hi, mask);
                let ht = self.s.m.bin(c, Bin::Shl, height, k14);
                let d2 = self.s.m.bin(c, Bin::Or, hi, ht);
                let ty = [0, 8, 9, 0, 10, 11, 12, 13][kind as usize];
                let base = k(self, 0xFAC | ty << 28);
                let last = self.s.m.bin(c, Bin::Shl, levels, k16);
                let d3 = self.s.m.bin(c, Bin::Or, base, last);
                // Bound or null (card #31). On the console a null view's dword 1 is 0
                // and a bound view's is not: the console compiler's GetDimensions
                // returns 0 exactly when dword 1 is 0 (its `ACCC` code), as D3D12
                // requires of a null view and forbids of a bound one; a valid image's
                // dword 1 holds its non-zero format code (public RDNA2 layout). So a
                // bound view gets a format mark (bit 20, the format field's lowest)
                // beside its width bits, and a null view (the host's width 0) dword 1
                // = 0. Its other dwords: 0, and no read of them is taken for a null
                // view unless proven to pass only through that view's null test
                // ([`Lower::null_guarded`]): the console's are not known.
                // `VICTORY_NULL_VIEW=0` (diagnosis only): the synthesis before card #31's
                // null view, to tell in game whether a fault comes from it.
                static NULL_VIEW_OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let off = *NULL_VIEW_OFF.get_or_init(|| {
                    crate::envs::var_os("VICTORY_NULL_VIEW").is_some_and(|v| v == "0")
                });
                let (d1, d2, d3, depth) = if off {
                    (d1, d2, d3, depth)
                } else {
                    let zero = k(self, 0);
                    let bound = self.s.m.cmp(c, pred::NE, raw_w, zero);
                    let mark = k(self, 1 << 20);
                    let d1 = self.s.m.bin(c, Bin::Or, d1, mark);
                    (
                        self.s.m.select(c, bound, d1, zero),
                        self.s.m.select(c, bound, d2, zero),
                        self.s.m.select(c, bound, d3, zero),
                        self.s.m.select(c, bound, depth, zero),
                    )
                };
                vec![(1, d1), (2, d2), (3, d3), (4, depth)]
            }
            None => {
                // A raw view counts bytes; the descriptor's record count is in elements.
                let n = match self.based.get(&h).copied() {
                    Some((_, Some(len))) => len,
                    Some((_, None)) => self.s.m.i32(u32::MAX),
                    None => field(self, 0),
                };
                let stride = used.map_or(0, |u| u.stride);
                let counted = inst
                    .write(Reg::S(code + first + 2))
                    .is_some_and(|v| self.read_as_number(v));
                let n = if props.0 & 0xFF == 11 && stride > 1 {
                    let k = self.s.m.i32(stride);
                    self.s.m.bin(c, Bin::UDiv, n, k)
                } else if props.0 & 0xFF == 11
                    && counted
                    && let Some(stride) = self.slot_stride(&src)?
                {
                    // Picked from the heap: the host's table has the stride.
                    let (i32t, one) = (self.s.t.i32, self.s.m.i32(1));
                    let k = self
                        .s
                        .op(c, "binary.i32", Attr::ReadNone, i32t, 39, &[stride, one]);
                    self.s.m.bin(c, Bin::UDiv, n, k)
                } else {
                    n
                };
                let mut words = vec![(2, n)];
                // Dword 1's stride (bits 16-29) where the element size is
                // known, the address's high bits 0: P.4's programs read it
                // (`s_bfe_u32 x, d1, 0xe0010`) to make the view raw, record
                // count times stride. Replaced below where the host can tell
                // the address.
                // Shortcut 3: metadata describes the shader binding; only the
                // runtime view identifies the stride of this descriptor.
                if stride > 1
                    && stride < 1 << 14
                    && crate::envs::var_os("VICTORY_ASSUME_DESCRIPTOR_STRIDE")
                        .is_some_and(|v| v == "1")
                {
                    words.push((1, self.s.m.i32(stride << 16)));
                } else if let Some(st) = self.slot_stride(&src)? {
                    // Read the view's own stride from the
                    // host's table by heap slot (`SLOT_STRIDES`), real data
                    // (P.4: 47,000 reads of `s_bfe_u32 x, d1, 0xe0010`).
                    let (k3fff, k16) = (self.s.m.i32(0x3FFF), self.s.m.i32(16));
                    let st = self.s.m.bin(c, Bin::And, st, k3fff);
                    words.push((1, self.s.m.bin(c, Bin::Shl, st, k16)));
                }
                // Its address too, where the code computes with it and the
                // host can tell it: dword 1 as the console's, the address's
                // bits 32-47 below the stride (public RDNA2 layout). The
                // stride is the view's own, from the host's word of it.
                // (datingesp-hash/victory-royale-private#35, ManateeGaming:
                // the address alone here made every `s_bfe_u32 x, d1,
                // 0xe0010` read 0, and the raw view the program then makes
                // of the buffer count elements as bytes.)
                let computed = (0..2u8).any(|k| {
                    inst.write(Reg::S(code + first + k))
                        .is_some_and(|v| self.computed_with(v, 6))
                });
                // (A descriptor nothing uses as one gets it whenever the host can tell it, as
                // a buffer whose address alone is read does.)
                if first == 0
                    && (computed || unused.is_some())
                    && let Some((lo, hi, word)) = self.view_address(site)
                {
                    let stride = match words.iter().find(|w| w.0 == 1) {
                        Some(w) => Some(w.1),
                        None => word
                            .or_else(|| self.slot_word(&src, true).ok().flatten())
                            .map(|word| {
                                let (k3fff, k16) = (self.s.m.i32(0x3FFF), self.s.m.i32(16));
                                let st = self.s.m.bin(c, Bin::And, word, k3fff);
                                self.s.m.bin(c, Bin::Shl, st, k16)
                            }),
                    };
                    let hi = match stride {
                        Some(stride) => {
                            let low16 = self.s.m.i32(0xFFFF);
                            let hi = self.s.m.bin(c, Bin::And, hi, low16);
                            self.s.m.bin(c, Bin::Or, hi, stride)
                        }
                        None => hi,
                    };
                    words.retain(|w| w.0 != 1);
                    words.extend([(0, lo), (1, hi)]);
                }
                words
            }
        };
        // The view's identity for dwords 0-1 (its address on the console)
        // where they are only compared for equality with other descriptors'
        // dwords 0-1 (waterfall loops, "did the texture change?") or used
        // as a descriptor: the heap slot in dword 0, 0 in dword 1. Same view,
        // same number; different views, different numbers (two slots naming
        // one texture compare unequal: a waterfall loop then takes one more
        // pass, a change test reloads; both still right). Proven per use
        // ([`Self::compare_only`]), never assumed.
        // `VICTORY_VIEW_IDENTITY=0` leaves them without value, as before.
        let identity_on = !crate::envs::var_os("VICTORY_VIEW_IDENTITY").is_some_and(|v| v == "0");
        let view_heap_site = self.is_view_heap_load(site);
        let mut identity: Option<Option<V>> = None;
        let mut nulls: Vec<(Value, bool)> = Vec::new();
        // The image's dwords 2 to 4 this load writes, for the null-view proof.
        if image.is_some() && null_guard_proof() {
            let sized: Vec<Value> = (0..count)
                .filter(|&k| matches!(k.wrapping_sub(u32::from(first)), 2..=4))
                .filter_map(|k| inst.write(Reg::S(code + k as u8)))
                .collect();
            let d1 = (0..count)
                .find(|&k| k.wrapping_sub(u32::from(first)) == 1)
                .and_then(|k| inst.write(Reg::S(code + k as u8)));
            let tests = d1.and_then(|v| self.d1_reads(v)).unwrap_or_default();
            if !self.null_guarded(&sized, &tests) {
                return Err(IMAGE_SIZE_UNGUARDED);
            }
        }
        for k in 0..count {
            if !keep(k) {
                continue;
            }
            let rel = k.wrapping_sub(u32::from(first));
            if rel == 1
                && image.is_some()
                && let Some(v) = inst.write(Reg::S(code + k as u8))
            {
                let Some(found) = self.d1_reads(v).or_else(|| d1_loose().then(Vec::new)) else {
                    return Err(IMAGE_DWORD1_BEYOND_WIDTH);
                };
                nulls.extend(found);
            }
            match words.iter().find(|w| w.0 == rel) {
                Some(&(_, x)) => self.write(inst, Reg::S(code + k as u8), x, None),
                None => {
                    if let Some(v) = inst.write(Reg::S(code + k as u8)) {
                        if identity_on && view_heap_site && rel < 2 && self.compare_only(v, rel) {
                            let id = *identity
                                .get_or_insert_with(|| self.heap_index(site, first, false).ok());
                            if let Some(id) = id {
                                // Emit `id` (the view's heap slot) for both rel 0 and rel 1 so
                                // standalone d1 comparisons distinguish distinct views rather
                                // than comparing `0 == 0`.
                                self.write(inst, Reg::S(code + k as u8), id, None);
                                continue;
                            }
                        }
                        static WHY_STALE_D1: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                        let why_stale_d1 = *WHY_STALE_D1
                            .get_or_init(|| crate::envs::var_os("VICTORY_WHY_STALE").is_some());
                        if why_stale_d1 && rel == 1 && image.is_none() {
                            let root = self
                                .scalar
                                .get(&site)
                                .and_then(|a| self.x.native.layout.get(a.param).map(|p| p.root));
                            let param = self.scalar.get(&site).map(|a| a.param);
                            eprintln!(
                                "WHY-STALE buffer d1 at {:#x} addr {:?} root {root:?} param {} used stride {:?} props {:#x}",
                                inst.machine.offset,
                                self.scalar.get(&site),
                                param.map_or("none".into(), |p| if p == crate::resource::MEMORY {
                                    "MEMORY".into()
                                } else {
                                    p.to_string()
                                }),
                                used.map(|u| u.stride),
                                props.0
                            );
                        }
                        self.vals.insert(v, Val::Missing(OTHER));
                        self.stale.insert(v);
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the scalar load at `site` reads from the view heap (a `Table`,
    /// `ResourceHeap`, or `MEMORY_LOADED` address — never `CODE`, `Descriptor`,
    /// `SamplerHeap`, or a `lane_copied` load).
    fn is_view_heap_load(&self, site: Site) -> bool {
        if self.x.res.lane_copied.contains(&site) {
            return false;
        }
        let Some(a) = self.scalar.get(&site).copied() else {
            return false;
        };
        if a.param == crate::resource::MEMORY {
            return a.offset == crate::resource::MEMORY_LOADED;
        }
        matches!(
            self.x.native.layout.get(a.param).map(|p| p.root),
            Some(RootType::Table | RootType::ResourceHeap)
        )
    }

    /// Whether `v`, a descriptor's dword `rel` (`0` or `1`), is only used as a
    /// descriptor or compared for equality with other view-heap descriptors'
    /// same dword `rel` ([`Self::ident_dword`]) that also receive the same
    /// heap-slot identity representation: followed through plain copies,
    /// unguarded plain `v_mov_b32`, joins of identity dwords, and
    /// `v_readfirstlane_b32`.
    fn compare_only(&self, v: Value, rel: u32) -> bool {
        let p = self.x.p;
        let mut todo = vec![v];
        let mut seen = std::collections::BTreeSet::new();
        while let Some(x) = todo.pop() {
            if !seen.insert(x) {
                continue;
            }
            if seen.len() > 512 {
                return false;
            }
            if let Some(pus) = self.idx.phi_uses.get(&x) {
                for &(bi, pi) in pus {
                    let ph = &p.blocks[bi].phis[pi];
                    // Reject mixed phis: every incoming edge of the join must
                    // also be a matching identity dword `rel`.
                    let mut leaves = Vec::new();
                    if !ph
                        .args
                        .iter()
                        .all(|&a| a == x || self.ident_dword(a, rel, &mut Vec::new(), &mut leaves))
                    {
                        return false;
                    }
                    todo.extend(leaves);
                    todo.push(ph.value);
                }
            }
            if let Some(ius) = self.idx.inst_uses.get(&x) {
                for &(bi, ii) in ius {
                    let i = &p.blocks[bi].insts[ii];
                    for &(reg, _) in i.reads.iter().filter(|r| r.1 == x) {
                        let name = i.name();
                        match name {
                            "s_mov_b32" | "s_mov_b64" => {
                                let k = match (&i.fields, reg) {
                                    (Fields::Sop { src, .. }, Reg::S(c)) => match src.first() {
                                        Some(Operand::Scalar { code, .. })
                                            if *code != NULL && c >= *code =>
                                        {
                                            usize::from(c - code)
                                        }
                                        _ => return false,
                                    },
                                    _ => return false,
                                };
                                match i.writes.get(k) {
                                    Some(&(_, w)) => todo.push(w),
                                    None => return false,
                                }
                                continue;
                            }
                            "v_mov_b32" => {
                                let Fields::Valu(f) = &i.fields else {
                                    return false;
                                };
                                if f.abs != 0 || f.neg != 0 || f.sdwa.is_some() || f.dpp.is_some() {
                                    return false;
                                }
                                // `x` must be `src[0]` (or kept in disabled lanes only if `src[0]`
                                // is also an identity dword); and if guarded, the old dst VGPR
                                // must also be an identity dword.
                                let src0 = match f.src.first() {
                                    Some(&Operand::Scalar { code, .. }) if code != NULL => {
                                        i.read(Reg::S(code))
                                    }
                                    Some(&Operand::Vector { reg, .. }) => i.read(Reg::V(reg)),
                                    _ => return false,
                                };
                                let Some(src0) = src0 else { return false };
                                let mut leaves = Vec::new();
                                if src0 != x
                                    && !self.ident_dword(src0, rel, &mut Vec::new(), &mut leaves)
                                {
                                    return false;
                                }
                                if self.x.st.guards[bi][ii].is_some()
                                    && let Some(Operand::Vector { reg: dreg, .. }) = f.dst
                                    && let Some(old) = i.read(Reg::V(dreg))
                                    && old != x
                                    && !self.ident_dword(old, rel, &mut Vec::new(), &mut leaves)
                                {
                                    return false;
                                }
                                todo.extend(leaves);
                                match i.writes.first() {
                                    Some(&(_, w)) => todo.push(w),
                                    None => return false,
                                }
                                continue;
                            }
                            "v_readfirstlane_b32" => {
                                let Fields::Valu(f) = &i.fields else {
                                    return false;
                                };
                                if f.abs != 0 || f.neg != 0 || f.sdwa.is_some() || f.dpp.is_some() {
                                    return false;
                                }
                                match i.writes.first() {
                                    Some(&(_, w)) => todo.push(w),
                                    None => return false,
                                }
                                continue;
                            }
                            _ => {}
                        }
                        let equality = (name.starts_with("s_cmp_eq_")
                            || name.starts_with("s_cmp_lg_")
                            || name.starts_with("v_cmp_eq_")
                            || name.starts_with("v_cmp_ne_")
                            || name.starts_with("v_cmpx_eq_")
                            || name.starts_with("v_cmpx_ne_"))
                            && (name.contains("_u32") || name.contains("_i32"))
                            && match &i.fields {
                                Fields::Valu(f) => f.sdwa.is_none() && f.dpp.is_none(),
                                _ => true,
                            };
                        if equality {
                            // Both sides must be matching view-heap descriptors' dword `rel`,
                            // and every partner leaf must also stay compare-only (so neither
                            // side gets a different representation such as `view_address`).
                            let mut leaves = Vec::new();
                            let non_exec = || {
                                i.reads.iter().filter(
                                    |r| !matches!(r.0, Reg::S(c) if c == EXEC || c == EXEC + 1),
                                )
                            };
                            let ok = non_exec().all(|r| {
                                r.1 == x || self.ident_dword(r.1, rel, &mut Vec::new(), &mut leaves)
                            });
                            if ok && non_exec().count() == 2 {
                                todo.extend(leaves);
                                continue;
                            }
                            if crate::envs::var_os("VICTORY_WHY_IDENTITY").is_some() {
                                eprintln!(
                                    "WHY-IDENTITY compared at {:#x} {name} with a non-descriptor",
                                    i.machine.offset
                                );
                            }
                            return false;
                        }
                        if !self.is_pure_descriptor_use(i, (bi, ii), reg) {
                            if crate::envs::var_os("VICTORY_WHY_IDENTITY").is_some() {
                                let k = match &i.fields {
                                    Fields::Sop { src, .. } => src
                                        .iter()
                                        .find_map(|o| match *o {
                                            Operand::Literal(x) => Some(format!("{x:#x}")),
                                            Operand::Const(c) => crate::resource::inline(c)
                                                .map(|x| format!("{x:#x}")),
                                            _ => None,
                                        })
                                        .unwrap_or_default(),
                                    _ => String::new(),
                                };
                                eprintln!(
                                    "WHY-IDENTITY used by {:#x} {name} {k}",
                                    i.machine.offset
                                );
                            }
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// Whether `v` comes, through plain copies, unguarded (or identity-preserving)
    /// `v_mov_b32`, joins and `v_readfirstlane_b32`, only from dword `rel` (`0` or `1`)
    /// of view-heap resource descriptor loads that receive the heap-slot identity
    /// in `descriptor_data` (appending those leaf values to `leaves`).
    fn ident_dword(
        &self,
        v: Value,
        rel: u32,
        seen: &mut Vec<Value>,
        leaves: &mut Vec<Value>,
    ) -> bool {
        if seen.contains(&v) {
            return true;
        }
        if seen.len() > 256 {
            return false;
        }
        seen.push(v);
        if let Some(&(b, i)) = self.phi_at.get(&v) {
            return self.x.p.blocks[b].phis[i]
                .args
                .iter()
                .all(|&a| self.ident_dword(a, rel, seen, leaves));
        }
        let Some(&(b, n)) = self.idx.def_site.get(&v) else {
            return false;
        };
        let p = self.x.p;
        let inst = &p.blocks[b].insts[n];
        let k = inst.writes.iter().position(|w| w.1 == v).unwrap_or(0);
        match inst.name() {
            "s_mov_b32" | "s_mov_b64" => {
                let src = match &inst.fields {
                    Fields::Sop { src, .. } => match src.first() {
                        Some(Operand::Scalar { code, .. }) if *code != NULL => {
                            inst.read(Reg::S(code + k as u8))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                src.is_some_and(|s| self.ident_dword(s, rel, seen, leaves))
            }
            "v_mov_b32" => {
                let Fields::Valu(f) = &inst.fields else {
                    return false;
                };
                if f.abs != 0 || f.neg != 0 || f.sdwa.is_some() || f.dpp.is_some() {
                    return false;
                }
                let src = match f.src.first() {
                    Some(&Operand::Scalar { code, .. }) if code != NULL => inst.read(Reg::S(code)),
                    Some(&Operand::Vector { reg, .. }) => inst.read(Reg::V(reg)),
                    _ => None,
                };
                let Some(src) = src else { return false };
                if !self.ident_dword(src, rel, seen, leaves) {
                    return false;
                }
                // Disabled lanes keep the destination VGPR's old value: when the
                // move is guarded, that old value must also be a matching identity dword.
                if self.x.st.guards[b][n].is_some() {
                    let Some(Operand::Vector { reg: dreg, .. }) = f.dst else {
                        return false;
                    };
                    let Some(old) = inst.read(Reg::V(dreg)) else {
                        return false;
                    };
                    if !self.ident_dword(old, rel, seen, leaves) {
                        return false;
                    }
                }
                true
            }
            "v_readfirstlane_b32" => {
                let Fields::Valu(f) = &inst.fields else {
                    return false;
                };
                if f.abs != 0 || f.neg != 0 || f.sdwa.is_some() || f.dpp.is_some() {
                    return false;
                }
                let Some(&Operand::Vector { reg, .. }) = f.src.first() else {
                    return false;
                };
                inst.read(Reg::V(reg))
                    .is_some_and(|s| self.ident_dword(s, rel, seen, leaves))
            }
            name if name.starts_with("s_load_dwordx") => {
                let site = (b, n);
                if !self.is_view_heap_load(site) {
                    return false;
                }
                // Find the resource descriptor use (or a twin load from the same address),
                // matching `descriptor_data`.
                let x = self.x;
                let use_of = |of: Site| self.idx.load_use.get(&of).copied();
                let address = self.scalar.get(&site).copied();
                let twin = || {
                    let a = address?;
                    let same = |s: Site| x.p.blocks[s.0].insts[s.1].name() == inst.name();
                    x.res
                        .scalar
                        .iter()
                        .filter(|(s, other)| *s != site && *other == a && same(*s))
                        .find_map(|(s, _)| use_of(*s))
                };
                let Some((at, first)) = use_of(site).or_else(twin) else {
                    return false;
                };
                if k != usize::from(first) + rel as usize {
                    return false;
                }
                let src = Source::Loaded { load: site, first };
                let used = self.used_kind(&src);
                let ui = &x.p.blocks[at.0].insts[at.1];
                let un = ui.name();
                let is_image =
                    matches!(ui.fields, Fields::Image { .. }) && !un.starts_with("image_bvh");
                if !is_image {
                    // Constant buffers never get identity values (they fail in `descriptor_data`).
                    if used.is_some_and(|u| u.kind == ResourceType::Cbv)
                        || (matches!(ui.fields, Fields::Smem { .. })
                            && !used.is_some_and(|u| u.kind == ResourceType::Srv))
                    {
                        return false;
                    }
                    // If `descriptor_data` replaces d0/d1 with `view_address`, this load
                    // carries a real console address rather than a heap-slot identity.
                    if first == 0
                        && let Fields::Smem {
                            data: Some(Operand::Scalar { code, .. }),
                            ..
                        } = inst.fields
                        && (0..2u8).any(|j| {
                            inst.write(Reg::S(code + j))
                                .is_some_and(|w| self.computed_with(w, 6))
                        })
                    {
                        return false;
                    }
                }
                if rel == 1 {
                    // Images put `(width - 1) << 30` in d1; buffers with metadata stride or
                    // `Table`/`ResourceHeap` slot strides put `stride << 16` in d1.
                    if is_image {
                        return false;
                    }
                    let stride = used.map_or(0, |u| u.stride);
                    if stride > 1 && stride < (1 << 14) {
                        return false;
                    }
                    let has_slot_stride = address
                        .and_then(|a| x.native.layout.get(a.param))
                        .is_some_and(|rp| {
                            matches!(rp.root, RootType::ResourceHeap | RootType::Table)
                        });
                    if has_slot_stride {
                        return false;
                    }
                }
                leaves.push(v);
                true
            }
            _ => false,
        }
    }

    /// What [`Self::descriptor_data`] makes of a descriptor load that nothing uses as a
    /// descriptor but whose dwords the code reads: the first dword, the handle properties,
    /// the image kind (none for a buffer), whether it is an unordered view, and its
    /// used-resource entry. An image's eight dwords read as a 2D texture's, a buffer's four
    /// as a raw view's where the code reads its record count (dword 2); none for anything
    /// else (a constant buffer, a sampler, a buffer whose address alone is read).
    // shortcut: an image whose kind nothing tells is taken for a 2D texture (the title's
    // reads are texel sizes of 2D textures: puddle masks, shadow masks); a host view of
    // another kind would answer its own sizes.
    #[allow(clippy::type_complexity)]
    fn unused_descriptor_kind(
        &self,
        inst: &Inst,
        site: Site,
        code: u8,
        count: u32,
    ) -> Option<(u8, (u32, u32), Option<u32>, bool, Option<&'a UsedResource>)> {
        // Kept per lane and compared (`Resources::lane_copied`), or a sampler's: the cases
        // `descriptor_data` handles on their own.
        if self.x.res.lane_copied.contains(&site) || self.idx.sampler_loads.contains(&site) {
            return None;
        }
        let used = self.used_kind(&Source::Loaded {
            load: site,
            first: 0,
        });
        if used.is_some_and(|u| !matches!(u.kind, ResourceType::Srv | ResourceType::Uav)) {
            return None;
        }
        let read = |k: u32| {
            inst.write(Reg::S(code + k as u8))
                .is_some_and(|v| self.idx.inst_uses.contains_key(&v))
        };
        let uav = used.is_some_and(|u| u.kind == ResourceType::Uav);
        let u = if uav { 0x1000 } else { 0 };
        match count {
            // width (dwords 1-2), height (2), levels (3), depth (4)
            8 if (1..5).any(read) && used.is_none_or(|u| u.dwords == 8) => {
                Some((0, (2 | u, 0x409), Some(2), uav, used))
            }
            // the record count
            4 if read(2) && used.is_none_or(|u| u.dwords == 4) => {
                Some((0, (11 | u, 0), None, uav, used))
            }
            _ => None,
        }
    }

    /// `s_load_dword*` from the program's constant table.
    fn code_smem(&mut self, inst: &Inst, a: Address) -> Result<(), Why> {
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            ..
        } = inst.fields
        else {
            return Err("a scalar load");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u32,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar load from the code"),
        };
        if a.dynamic2.is_some() {
            return Err("a scalar load from the code with two computed terms");
        }
        let c = self.cur;
        let mut addr = self.s.m.i32(a.offset);
        if let Some(value) = a.dynamic {
            let mut d = self.i32_of(value)?;
            // A term held per lane reached the address through
            // `v_readfirstlane_b32`: the first lane's.
            let per_lane = self.def_block.get(&value).is_some_and(|&b| {
                let writes = |i: &Inst| {
                    i.writes
                        .iter()
                        .any(|w| w.1 == value && matches!(w.0, Reg::V(_)))
                };
                self.x.p.blocks[b].insts.iter().any(writes)
            });
            if per_lane {
                self.s.flags |= flags::WAVE_OPS;
                let i32t = self.s.t.i32;
                let first = self
                    .s
                    .op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[d]);
                d = if self.s.pixel {
                    let helper = self.helper_lane();
                    self.s.m.select(c, helper, d, first)
                } else {
                    first
                };
            }
            addr = self.s.m.bin(c, Bin::Add, addr, d);
        }
        for k in 0..count {
            let off = self.s.m.i32(4 * k);
            let at = self.s.m.bin(c, Bin::Add, addr, off);
            let x = self.code_dword(at)?;
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        Ok(())
    }

    /// The handle a constant buffer `src` is read through as raw bytes, or
    /// `None` to read it as a constant buffer.
    ///
    /// The console takes constant buffers on 16 bytes, the host on 256: the
    /// layer copied each one the title's tables name into upload memory of
    /// its own at every submission (some 23,000 a frame of the city, out of
    /// the title's graphics memory, which renderer port 1 has the card read
    /// in place), and each root one not on 256 bytes (64 KiB each). A raw
    /// view starts on 16 bytes and a root SRV anywhere on 4, so read so the
    /// card can take the title's bytes where they are:
    /// - a table's (or one picked from the view heap): through the raw twin
    ///   of its slot ([`super::shader::raw_views`]), which the host makes a
    ///   raw view of the same bytes; a twin's reads end where the view does,
    ///   as a constant buffer's do;
    /// - a root one: as the root SRV `t<slot>` in [`super::shader::ROOT_CBV_SPACE`],
    ///   which the host binds at the title's address like any root SRV.
    ///
    /// Anything else (a descriptor built otherwise, or chosen between kinds of
    /// parameter) stays a constant buffer.
    fn constants_raw(&mut self, site: Site, src: &Source) -> Result<Option<V>, Why> {
        let records = super::shader::records() != 0;
        if let Source::Built { address, .. } = src {
            if self.root_copy.is_some() {
                return Ok(None);
            }
            let Some(&rp) = self.x.native.layout.get(address.param) else {
                return Ok(None);
            };
            let kind = self
                .x
                .native
                .used
                .iter()
                .find(|u| u.user_data == rp.user_data)
                .map(|u| u.kind);
            if rp.root == RootType::Descriptor && matches!(kind, Some(ResourceType::Cbv) | None) {
                if records {
                    return Ok(Some(self.root_view(rp.slot, false)));
                }
                return Ok(Some(self.s.root_srv_handle(rp.slot)));
            }
            return Ok(None);
        }
        if !records && super::shader::raw_views() == 0 {
            return Ok(None);
        }
        let x = self.x;
        let scalar = &self.scalar;
        let through_heap = src.leaves().iter().all(|leaf| match leaf {
            Source::Loaded { load, .. } | Source::Fetched { load, .. } => scalar
                .get(load)
                .and_then(|a| x.native.layout.get(a.param))
                .is_some_and(|p| matches!(p.root, RootType::Table | RootType::ResourceHeap)),
            _ => false,
        });
        if !through_heap {
            return Ok(None);
        }
        // (Raw, so `raw_twin` gives the twin's index.)
        Ok(Some(self.handle(site, src, false, (11, 0))?))
    }

    /// The dword at a computed byte address of a constant buffer.
    fn cbuffer_dword(&mut self, h: V, a: V) -> V {
        let c = self.cur;
        let four = self.s.m.i32(4);
        let ri = self.s.m.bin(c, Bin::LShr, a, four);
        let r = self.s.op(
            c,
            "cbufferLoadLegacy.i32",
            Attr::ReadOnly,
            self.s.t.cbuf_ret,
            59,
            &[h, ri],
        );
        let two = self.s.m.i32(2);
        let three = self.s.m.i32(3);
        let comp = self.s.m.bin(c, Bin::LShr, a, two);
        let comp = self.s.m.bin(c, Bin::And, comp, three);
        let mut x = self.s.m.extract(c, r, 0);
        for j in 1..4 {
            let e = self.s.m.extract(c, r, j);
            let jc = self.s.m.i32(j);
            let is = self.s.m.cmp(c, pred::EQ, comp, jc);
            x = self.s.m.select(c, is, e, x);
        }
        x
    }

    /// `channels` channels of the element at byte `off` of raw buffer `h`,
    /// converted from the GFX10 buffer format `format` as the hardware's
    /// typed loads do (channels past the format's read 0, 0, 0, 1).
    // shortcut: the descriptor's channel swizzle is taken as the identity
    // (it is for raw views and the descriptors code builds), elements of 4
    // bytes or more as dword-aligned.
    fn format_load(&mut self, h: V, off: V, format: u8, channels: u32) -> Result<Vec<V>, Why> {
        let (bits, numeric) = buffer_format(format).ok_or("a buffer format")?;
        let c = self.cur;
        let total: u32 = bits.iter().sum();
        let (u, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
        let load = |l: &mut Self, at: V, n: u32| -> Vec<V> {
            let mask = l.s.m.i8((1u8 << n) - 1);
            let r = l.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                l.s.t.res_ret,
                139,
                &[h, at, u, mask, align],
            );
            (0..n)
                .map(|k| {
                    let x = l.s.m.extract(c, r, k);
                    l.as_int(x)
                })
                .collect()
        };
        let words = if total < 32 {
            // A byte or half inside the dword that holds it.
            let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
            let at = self.s.m.bin(c, Bin::And, off, not3);
            let w = load(self, at, 1)[0];
            let byte = self.s.m.bin(c, Bin::And, off, three);
            let sh = self.s.m.bin(c, Bin::Shl, byte, three);
            vec![self.s.m.bin(c, Bin::LShr, w, sh)]
        } else {
            load(self, off, total / 32)
        };
        let float = |l: &mut Self, f: V| l.as_int(f);
        let mut out = Vec::new();
        let mut at = 0;
        for &w in bits {
            let word = words[(at / 32) as usize];
            let field = if w == 32 {
                word
            } else {
                let sh = self.s.m.i32(at % 32);
                let t = self.s.m.bin(c, Bin::LShr, word, sh);
                let m = self.s.m.i32((1 << w) - 1);
                self.s.m.bin(c, Bin::And, t, m)
            };
            at += w;
            // Sign-extended from the field's top bit.
            let signed = |l: &mut Self| {
                if w == 32 {
                    return field;
                }
                let k = l.s.m.i32(32 - w);
                let t = l.s.m.bin(c, Bin::Shl, field, k);
                l.s.m.bin(c, Bin::AShr, t, k)
            };
            let f32t = self.s.t.f32;
            // A normalized format's ends are exactly 1.0 and -1.0. The host
            // may divide through a reciprocal and land just below 1.0: RDNA
            // 4 loaded 16_16_UNORM's 65535 as the half 0x3BFF, not 0x3C00.
            let x = match numeric {
                Numeric::Unorm => {
                    let top = (1u64 << w) - 1;
                    let q = if w <= 16 {
                        let q = self.norm_quotient(field, w);
                        self.as_float(q)
                    } else {
                        let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                        let max = self.s.m.f32((top as f32).to_bits());
                        self.s.m.bin(c, Bin::SDiv, f, max)
                    };
                    let (high, one) = (self.s.m.i32(top as u32), self.s.m.f32(1.0f32.to_bits()));
                    let at_top = self.s.m.cmp(c, pred::EQ, field, high);
                    let q = self.s.m.select(c, at_top, one, q);
                    float(self, q)
                }
                Numeric::Snorm => {
                    let s = signed(self);
                    let top = (1u32 << (w - 1)) - 1;
                    let q = if w <= 17 {
                        // The magnitude's quotient, signed (codes at and
                        // below -top are -1.0 below).
                        let (zero, sign) = (self.s.m.i32(0), self.s.m.i32(0x8000_0000));
                        let neg = self.s.m.cmp(c, pred::SLT, s, zero);
                        let minus = self.s.m.bin(c, Bin::Sub, zero, s);
                        let m = self.s.m.select(c, neg, minus, s);
                        let q = self.norm_quotient(m, w - 1);
                        let sign = self.s.m.select(c, neg, sign, zero);
                        let q = self.s.m.bin(c, Bin::Or, q, sign);
                        self.as_float(q)
                    } else {
                        let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                        let max = self.s.m.f32((top as f32).to_bits());
                        self.s.m.bin(c, Bin::SDiv, f, max)
                    };
                    // The lowest value is -1.0 too, as is the one above it.
                    let (high, one) = (self.s.m.i32(top), self.s.m.f32(1.0f32.to_bits()));
                    let at_top = self.s.m.cmp(c, pred::SGE, s, high);
                    let q = self.s.m.select(c, at_top, one, q);
                    let low = self.s.m.i32(top.wrapping_neg());
                    let minus_one = self.s.m.f32((-1.0f32).to_bits());
                    let at_bottom = self.s.m.cmp(c, pred::SLE, s, low);
                    let q = self.s.m.select(c, at_bottom, minus_one, q);
                    float(self, q)
                }
                Numeric::Uscaled => {
                    let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                    float(self, f)
                }
                Numeric::Sscaled => {
                    let s = signed(self);
                    let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                    float(self, f)
                }
                Numeric::Uint => field,
                Numeric::Sint => signed(self),
                Numeric::Float if w == 32 => field,
                Numeric::Float => {
                    let h = match half_shift(w) {
                        0 => field,
                        k => {
                            let sh = self.s.m.i32(k);
                            self.s.m.bin(c, Bin::Shl, field, sh)
                        }
                    };
                    let f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
                    float(self, f)
                }
            };
            out.push(x);
        }
        let one = match numeric {
            Numeric::Uint | Numeric::Sint => 1,
            _ => 1.0f32.to_bits(),
        };
        for k in out.len() as u32..channels {
            out.push(self.s.m.i32(if k == 3 { one } else { 0 }));
        }
        out.truncate(channels as usize);
        Ok(out)
    }

    /// The bits of the float nearest to `a / d`, `d = 2^w - 1`, for codes
    /// `0 <= a < d` and `w <= 16`: what the console's buffer unit gives for
    /// a normalized code. The host's division is not exact (the RX 6700 XT
    /// returns 8-bit codes one ulp high and some 16-bit codes one ulp low),
    /// and titles truncate `x * d` back to the code (a material index in a
    /// vertex colour's alpha), which a quotient one ulp low turns into the
    /// code below.
    ///
    /// `Q = floor(a * 2^32 / d) = a * K + floor(a * r / d)` with `K =
    /// floor(2^32 / d)` and `r = 2^32 mod d` (no division when `r` is 1:
    /// widths dividing 32). `a / d` is never exact for `0 < a < d` (`d`
    /// odd, `r` coprime to it), so `Q` rounds to 24 bits up exactly when
    /// its highest dropped bit is set, and the result is that integer (at
    /// most 2^24, so its conversion is exact on any host) scaled by a power
    /// of two; `Q` itself when it fits, the quotient's further bits then
    /// lying below half an ulp. That holds for every code of every width but
    /// 11 and 12 (checked for all codes of widths 2 to 16), which take
    /// [`Self::exact_norm`]. The host's conversion of a larger integer is
    /// not relied on: WARP rounds those above 2^31 otherwise.
    fn norm_quotient(&mut self, a: V, w: u32) -> V {
        if matches!(w, 11 | 12) {
            return self.exact_norm(a, w);
        }
        let c = self.cur;
        let d = (1u64 << w) - 1;
        let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
        let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
        let (one, kv) = (k(self, 1), k(self, kk));
        let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
        if r != 1 {
            let (rv, dv) = (k(self, r), k(self, d));
            let t = self.s.m.bin(c, Bin::Mul, a, rv);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            q = self.s.m.bin(c, Bin::Add, q, more);
        }
        // The bits to drop (1 to 8) from the exponent of `q >> 8`, which
        // converts exactly (fewer than 25 bits); none when `q` fits.
        let k8 = k(self, 8);
        let top = self.s.m.bin(c, Bin::LShr, q, k8);
        let top = self.s.m.cast(c, Cast::UiToFp, top, self.s.t.f32);
        let top = self.as_int(top);
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::LShr, top, k23);
        let bias = k(self, 127 + 15);
        let shift = self.s.m.bin(c, Bin::Sub, e, bias);
        let (zero, b24) = (k(self, 0), k(self, 1 << 24));
        let fits = self.s.m.cmp(c, pred::IULT, q, b24);
        let shift = self.s.m.select(c, fits, zero, shift);
        // Rounded up when the highest dropped bit is set: `a / d` is never
        // exact, so a dropped half is more than half, never a tie.
        let up = self.s.m.bin(c, Bin::Shl, q, one);
        let up = self.s.m.bin(c, Bin::LShr, up, shift);
        let up = self.s.m.bin(c, Bin::And, up, one);
        let m = self.s.m.bin(c, Bin::LShr, q, shift);
        let m = self.s.m.bin(c, Bin::Add, m, up);
        // At most 2^24: exact as a float, and so its scale by 2^(shift - 32).
        let f = self.s.m.cast(c, Cast::UiToFp, m, self.s.t.f32);
        let b95 = k(self, 127 - 32);
        let scale = self.s.m.bin(c, Bin::Add, shift, b95);
        let scale = self.s.m.bin(c, Bin::Shl, scale, k23);
        let scale = self.as_float(scale);
        let f = self.s.m.bin(c, Bin::Mul, f, scale);
        self.as_int(f)
    }

    /// [`Self::norm_quotient`] in integers only, for any width up to 16: `Q`
    /// as there, 8 more bits when that leaves fewer than 25 (codes of wide
    /// formats near 0), then rounded to 24 bits to nearest even with the
    /// remainder as sticky bit, and assembled as float bits.
    fn exact_norm(&mut self, a: V, w: u32) -> V {
        let c = self.cur;
        let d = (1u64 << w) - 1;
        let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
        let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
        let (one, zero, dv, k8) = (k(self, 1), k(self, 0), k(self, d), k(self, 8));
        let kv = k(self, kk);
        let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
        let mut rem = a;
        if r != 1 {
            let rv = k(self, r);
            let t = self.s.m.bin(c, Bin::Mul, a, rv);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            q = self.s.m.bin(c, Bin::Add, q, more);
            rem = self.s.m.bin(c, Bin::URem, t, dv);
        }
        // The exponent's bias less the 32 (or 40) fraction bits of `q`; the
        // shift below is added.
        let mut bias = k(self, 127 + 23 - 32);
        if kk < 1 << 24 {
            // Fewer than 25 bits for the smallest codes: 8 more.
            let t = self.s.m.bin(c, Bin::Shl, rem, k8);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            let rest = self.s.m.bin(c, Bin::URem, t, dv);
            let wide = self.s.m.bin(c, Bin::Shl, q, k8);
            let wide = self.s.m.bin(c, Bin::Or, wide, more);
            let limit = k(self, 1 << 24);
            let small = self.s.m.cmp(c, pred::IULT, q, limit);
            q = self.s.m.select(c, small, wide, q);
            rem = self.s.m.select(c, small, rest, rem);
            let b40 = k(self, 127 + 23 - 40);
            bias = self.s.m.select(c, small, b40, bias);
        }
        // Bits to drop: the bit length less 24, 1 to 8.
        let mut shift = one;
        for bit in 25..32 {
            let at = k(self, 1 << bit);
            let ge = self.s.m.cmp(c, pred::IUGE, q, at);
            let add = self.s.m.select(c, ge, one, zero);
            shift = self.s.m.bin(c, Bin::Add, shift, add);
        }
        let mant = self.s.m.bin(c, Bin::LShr, q, shift);
        let below = self.s.m.bin(c, Bin::Sub, shift, one);
        let half = self.s.m.bin(c, Bin::LShr, q, below);
        let half = self.s.m.bin(c, Bin::And, half, one);
        let low = self.s.m.bin(c, Bin::Shl, one, below);
        let low = self.s.m.bin(c, Bin::Sub, low, one);
        let low = self.s.m.bin(c, Bin::And, q, low);
        let rest = self.s.m.bin(c, Bin::Or, low, rem);
        let sticky = self.s.m.cmp(c, pred::NE, rest, zero);
        let odd = self.s.m.bin(c, Bin::And, mant, one);
        let tie = self.s.m.select(c, sticky, one, odd);
        let up = self.s.m.bin(c, Bin::And, half, tie);
        let mant = self.s.m.bin(c, Bin::Add, mant, up);
        // Rounding up to 2^24 moves to the next exponent.
        let k24 = k(self, 24);
        let carry = self.s.m.bin(c, Bin::LShr, mant, k24);
        let mant = self.s.m.bin(c, Bin::LShr, mant, carry);
        let e = self.s.m.bin(c, Bin::Add, bias, shift);
        let e = self.s.m.bin(c, Bin::Add, e, carry);
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::Shl, e, k23);
        let fraction = k(self, 0x7F_FFFF);
        let m = self.s.m.bin(c, Bin::And, mant, fraction);
        let bits = self.s.m.bin(c, Bin::Or, e, m);
        let is_zero = self.s.m.cmp(c, pred::EQ, a, zero);
        self.s.m.select(c, is_zero, zero, bits)
    }

    /// Channels of buffer format `format`, as [`Self::format_load`] gives
    /// them, as d16 data: 16 bits each, two per dword, low half first (an
    /// odd last high half 0). Integer formats keep their low 16 bits; the
    /// others become f16.
    fn d16_channels(&mut self, format: u8, channels: Vec<V>) -> Result<Vec<V>, Why> {
        let (_, numeric) = buffer_format(format).ok_or("a buffer format")?;
        let c = self.cur;
        let mut halves = Vec::new();
        for x in channels {
            halves.push(if matches!(numeric, Numeric::Uint | Numeric::Sint) {
                let m = self.s.m.i32(0xFFFF);
                self.s.m.bin(c, Bin::And, x, m)
            } else {
                let (f, i32t) = (self.as_float(x), self.s.t.i32);
                self.s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
            });
        }
        let mut out = Vec::new();
        for pair in halves.chunks(2) {
            out.push(match *pair {
                [lo, hi] => {
                    let k16 = self.s.m.i32(16);
                    let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                    self.s.m.bin(c, Bin::Or, lo, hi)
                }
                [lo] => lo,
                _ => unreachable!("chunks of one or two"),
            });
        }
        Ok(out)
    }

    /// The byte offset a buffer descriptor built around a root descriptor adds
    /// (constant and computed parts); none for other descriptors.
    fn built_offset(&mut self, src: &Source) -> Result<(u32, Option<V>), Why> {
        match src {
            Source::Built { address, .. } => {
                let mut x = match address.dynamic {
                    Some(v) => Some(self.i32_of(v)?),
                    None => None,
                };
                if let (Some(v), Some(d)) = (address.dynamic2, x) {
                    let v = self.i32_of(v)?;
                    x = Some(self.s.m.bin(self.cur, Bin::Add, d, v));
                }
                if let Some(bias) = self.root_bias(address.param) {
                    x = Some(match x {
                        Some(d) => self.s.m.bin(self.cur, Bin::Add, d, bias),
                        None => bias,
                    });
                }
                Ok((address.offset, x))
            }
            _ => Ok((0, None)),
        }
    }

    /// For a root view the host binds as a raw view that may begin before
    /// the title's address (`shader.rs` `USER_VIEW_BIAS`): the bytes to add
    /// to offsets through it. Every root UAV (root SRVs keep the views they
    /// have).
    fn root_bias(&mut self, param: usize) -> Option<V> {
        use super::shader::USER_VIEW_BIAS;
        if super::shader::records() != 0 {
            return None;
        }
        let rp = *self.x.native.layout.get(param)?;
        // (Title memory by address where the user-data table is spilled:
        // [`Lower::root_memory`].)
        if rp.root != RootType::Descriptor || crate::spill::is_spilled(self.x.native) {
            return None;
        }
        let kind = self
            .x
            .native
            .used
            .iter()
            .find(|u| u.user_data == rp.user_data)
            .map(|u| u.kind);
        (kind == Some(ResourceType::Uav))
            .then(|| self.host_word(RootType::Other(USER_VIEW_BIAS), rp.slot, 0))
    }

    fn table_place(&self, src: &Source) -> Option<(u8, u32)> {
        let Source::Loaded { load, first } = src else {
            return None;
        };
        let a = self.scalar.get(load)?;
        let rp = self.x.native.layout.get(a.param)?;
        (rp.root == RootType::Table && a.dynamic.is_none())
            .then(|| (rp.slot, a.offset / 4 + u32::from(*first)))
    }

    /// The used-resource entry a descriptor loaded from a table falls in.
    fn used_kind(&self, src: &Source) -> Option<&'a UsedResource> {
        if let Source::Phi { args, .. } | Source::Select { args, .. } | Source::Lanes { args, .. } =
            src
        {
            return self.used_kind(args.first()?);
        }
        if let Source::LanePhi { args, .. } = src {
            return args.iter().flatten().find_map(|a| self.used_kind(a));
        }
        if let Source::Built { address, .. } = src {
            let rp = self.x.native.layout.get(address.param)?;
            return self
                .x
                .native
                .used
                .iter()
                .find(|u| u.root == RootType::Descriptor && u.user_data == rp.user_data);
        }
        let (Source::Loaded { load, first } | Source::Fetched { load, first }) = src else {
            return None;
        };
        let a = self.scalar.get(load)?;
        let rp = self.x.native.layout.get(a.param)?;
        if rp.root != RootType::Table {
            return None;
        }
        let dword = (a.offset / 4) + u32::from(*first);
        self.x
            .native
            .used
            .iter()
            .filter(|u| {
                u.root == RootType::Table
                    && u.user_data == rp.user_data
                    && u.table_offset_dwords <= dword
            })
            .max_by_key(|u| u.table_offset_dwords)
    }

    /// A handle for the descriptor `src` read at `site`.
    fn handle(
        &mut self,
        site: Site,
        src: &Source,
        sampler: bool,
        props: (u32, u32),
    ) -> Result<V, Why> {
        match src {
            Source::Loaded { load, first } => {
                let entry = self.s.entry;
                if super::shader::records() != 0
                    && !sampler
                    && let Some(&h) = self.handles.get(&(entry, *load, *first, sampler, props))
                {
                    return Ok(h);
                }
                if let Some(locator) = self.fixed_locator(*load, *first, sampler) {
                    let here = std::mem::replace(&mut self.cur, entry);
                    let h = self.view_handle(src, locator, sampler, false, props);
                    self.cur = here;
                    let h = h?;
                    self.handles
                        .insert((entry, *load, *first, sampler, props), h);
                    return Ok(h);
                }
                let key = (self.cur, *load, *first, sampler, props);
                if let Some(&h) = self.handles.get(&key) {
                    return Ok(h);
                }
                let index = self.heap_index(*load, *first, sampler)?;
                // A waterfall loop's load at the first lane's offset reads
                // each lane's own entry (see `resource::Waterfall`).
                let per_lane = self.x.res.waterfall.loads.contains(load);
                let h = self.view_handle(src, index, sampler, per_lane, props)?;
                self.handles.insert(key, h);
                Ok(h)
            }
            Source::Constant(words) if sampler => {
                let n = self.register_sampler(words, props.0 & 0x8000 != 0)?;
                Ok(self.s.sampler_handle(self.cur, n))
            }
            Source::Constant(w) => {
                if crate::envs::var_os("VICTORY_WHY_CONSTANT").is_some() {
                    eprintln!(
                        "WHY-CONSTANT resource descriptor {:08x?} at {:#x} {}",
                        w,
                        self.x.p.blocks[site.0].insts[site.1].machine.offset,
                        self.x.p.blocks[site.0].insts[site.1].name()
                    );
                }
                Err("a constant resource descriptor")
            }
            Source::Built { .. } if self.root_copy.is_some() => self.root_copy.ok_or("no copy"),
            Source::Built { address, .. } => {
                let rp = *self
                    .x
                    .native
                    .layout
                    .get(address.param)
                    .ok_or("a descriptor built around a table in the code")?;
                let kind = self
                    .x
                    .native
                    .used
                    .iter()
                    .find(|u| u.user_data == rp.user_data)
                    .map(|u| u.kind);
                if super::shader::records() != 0 && rp.root == RootType::Descriptor {
                    return match (kind, props.0) {
                        (Some(ResourceType::Cbv | ResourceType::Srv) | None, 11) => {
                            Ok(self.root_view(rp.slot, false))
                        }
                        (Some(ResourceType::Uav), 11 | 0x100b) => Ok(self.root_view(rp.slot, true)),
                        (Some(ResourceType::Srv), 0x100b) => Err("a write through a root SRV"),
                        (Some(ResourceType::Cbv) | None, 13) => {
                            Err("a root constant buffer read as one")
                        }
                        _ => Err("a typed root view"),
                    };
                }
                match (rp.root, kind, props.0) {
                    (RootType::Descriptor, Some(ResourceType::Cbv) | None, 13) => {
                        Ok(self.s.root_cbv_handle(rp.slot))
                    }
                    (RootType::Descriptor, Some(ResourceType::Srv), 11) => {
                        Ok(self.s.root_srv_handle(rp.slot))
                    }
                    // A root UAV: a raw buffer whether the access reads
                    // (11) or writes (11 with the UAV bit). Indexed
                    // accesses reach here as raw ones at index times the
                    // entry's stride (`buffer`).
                    (RootType::Descriptor, Some(ResourceType::Uav), 11 | 0x100b) => {
                        Ok(self.s.root_uav_handle(rp.slot))
                    }
                    (RootType::Descriptor, Some(ResourceType::Srv), 0x100b) => {
                        Err("a write through a root SRV")
                    }
                    _ => Err("a typed root view"),
                }
            }
            Source::Phi { block, args } => {
                let _ = site;
                let phi = self.descriptor_phi(*block, args, sampler, 8)?;
                self.view_handle(src, phi, sampler, false, props)
            }
            Source::Select { scc, args } => {
                // The heap index of each choice, picked by SCC (uniform).
                let [
                    Source::Loaded { load: a, first: fa },
                    Source::Loaded { load: b, first: fb },
                ] = args[..]
                else {
                    return Err("a descriptor chosen by a condition");
                };
                let cond = match self.get(*scc)? {
                    Val::Bit(x) => x,
                    _ => return Err("SCC without a value"),
                };
                let set = self.heap_index(a, fa, sampler)?;
                let clear = self.heap_index(b, fb, sampler)?;
                let index = self.s.m.select(self.cur, cond, set, clear);
                self.view_handle(src, index, sampler, false, props)
            }
            Source::Fetched { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => {
                // A descriptor each lane has its own of (a waterfall loop
                // reads it from the first active lane): each lane's heap
                // index, non-uniform.
                let index = self.lane_heap_index(src, sampler)?;
                self.view_handle(src, index, sampler, true, props)
            }
        }
    }

    /// The heap index to read descriptor `src` at, `index` being the title's:
    /// for a buffer read as raw bytes, through a table or picked from the
    /// heap itself (or picked and read as a constant buffer), the host's raw
    /// twin of that slot ([`super::shader::raw_views`]), whose reads end where
    /// the view does. Everything else (textures, typed buffers, tables'
    /// constant buffers) stays in place. And whether it is a twin's (inside
    /// the host's heap).
    ///
    /// Tables too: a view that does not begin on 16 bytes cannot be raw, and
    /// a pixel program of the main pass (3711fdad456538a1, stopped at in the
    /// device losses of runs n03 and n04) reads a structured one of 8 byte
    /// elements at 8 as raw bytes per lane.
    fn fixed_locator(&mut self, load: Site, first: u8, sampler: bool) -> Option<V> {
        if super::shader::records() == 0 || sampler || self.x.res.waterfall.loads.contains(&load) {
            return None;
        }
        let a = self
            .scalar
            .get(&load)
            .copied()
            .filter(|a| a.dynamic.is_none())?;
        if self.x.native.layout.get(a.param)?.root != RootType::Table {
            return None;
        }
        let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
        if !matches!(
            &li.fields,
            Fields::Smem {
                soffset: Operand::Scalar { code: NULL, .. },
                ..
            }
        ) {
            return None;
        }
        let Val::I32(base) = self.user(a.param, 0) else {
            return None;
        };
        let entry = self.s.entry;
        let k = self.s.m.i32(a.offset.wrapping_add(4 * u32::from(first)));
        let at = self.s.m.bin(entry, Bin::Add, base, k);
        let whole = self.s.m.i32(!31);
        Some(self.s.m.bin(entry, Bin::And, at, whole))
    }

    fn view_handle(
        &mut self,
        src: &Source,
        index: V,
        sampler: bool,
        nonuniform: bool,
        props: (u32, u32),
    ) -> Result<V, Why> {
        if super::shader::records() != 0 && !sampler {
            return self.record_handle(index, nonuniform, props);
        }
        let (index, bounded) = self.raw_twin(src, index, sampler, props);
        Ok(self
            .s
            .heap_handle_at(self.cur, index, sampler, nonuniform, props, bounded))
    }

    fn records_handle(&mut self) -> V {
        if let Some(h) = self.records_view {
            return h;
        }
        let entry = self.s.entry;
        let slot = self.s.m.i32(super::shader::records());
        let h = self
            .s
            .heap_handle_at(entry, slot, false, false, (11, 0), true);
        self.records_view = Some(h);
        h
    }

    fn raw_words(&mut self, h: V, at: V) -> [V; 4] {
        let c = self.cur;
        let (u, al, mask) = (
            self.s.m.undef(self.s.t.i32),
            self.s.m.i32(4),
            self.s.m.i8(15),
        );
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, at, u, mask, al],
        );
        [0, 1, 2, 3].map(|n| {
            let x = self.s.m.extract(c, r, n);
            self.as_int(x)
        })
    }

    fn record_load(&mut self, locator: V) -> [V; 4] {
        let key = (self.cur, locator);
        if let Some(&words) = self.record_loads.get(&key) {
            return words;
        }
        let h = self.records_handle();
        let words = self.raw_words(h, locator);
        self.record_loads.insert(key, words);
        words
    }

    fn records_table_handle(&mut self) -> V {
        match self.records_table {
            Some(h) => h,
            None => {
                let entry = self.s.entry;
                let slot = self
                    .s
                    .m
                    .i32(super::shader::records() + 2 * super::shader::RECORDS_CHUNKS);
                let h = self
                    .s
                    .heap_handle_at(entry, slot, false, false, (11, 0), true);
                self.records_table = Some(h);
                h
            }
        }
    }

    fn record_range(&mut self, locator: V) -> [V; 4] {
        use super::shader::{RECORD_TAG, RECORDS_ENTRIES};
        let key = (self.cur, locator);
        if let Some(&range) = self.record_ranges.get(&key) {
            return range;
        }
        let [tag, first, second, _] = self.record_load(locator);
        let table = self.records_table_handle();
        let c = self.cur;
        let i32t = self.s.t.i32;
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (k30, k8, k15, k4, zero) =
            (k(self, 30), k(self, 8), k(self, 15), k(self, 4), k(self, 0));
        let kind = self.s.m.bin(c, Bin::LShr, second, k30);
        let (one, two) = (k(self, 1), k(self, 2));
        let constant = self.s.m.cmp(c, pred::EQ, kind, one);
        let placed = self.s.m.cmp(c, pred::EQ, kind, two);
        let entry = self.s.m.cmp(c, pred::EQ, kind, zero);
        let shapes = k(self, 0x3F_FFFF);
        let shape = self.s.m.bin(c, Bin::LShr, second, k8);
        let shape = self.s.m.bin(c, Bin::And, shape, shapes);
        let entries = k(self, RECORDS_ENTRIES);
        let shape = self.s.m.bin(c, Bin::Add, shape, entries);
        let last = k(self, RECORDS_ENTRIES - 2);
        let named = self
            .s
            .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[first, last]);
        self.s.m.tag(named, Tag::Clamp);
        let none = k(self, RECORDS_ENTRIES - 1);
        let row = self.s.m.select(c, entry, named, none);
        let row = self.s.m.select(c, placed, shape, row);
        let at = self.s.m.bin(c, Bin::Shl, row, k4);
        let [off_lo, off_hi, table_len, word] = self.raw_words(table, at);
        let at_lo = self.s.m.select(c, entry, zero, first);
        let (low15, low8) = (k(self, 0x7FFF), k(self, 0xFF));
        let constant_hi = self.s.m.bin(c, Bin::And, second, low15);
        let placed_hi = self.s.m.bin(c, Bin::And, second, low8);
        let at_hi = self.s.m.select(c, placed, placed_hi, zero);
        let at_hi = self.s.m.select(c, constant, constant_hi, at_hi);
        let lo = self.s.m.bin(c, Bin::Add, at_lo, off_lo);
        let wrapped = self.s.m.cmp(c, pred::IULT, lo, at_lo);
        let carry = self.s.m.cast(c, Cast::ZExt, wrapped, i32t);
        let hi = self.s.m.bin(c, Bin::Add, at_hi, off_hi);
        let hi = self.s.m.bin(c, Bin::Add, hi, carry);
        let code = self.s.m.bin(c, Bin::LShr, second, k15);
        let code = self.s.m.bin(c, Bin::And, code, low15);
        let (small, low14) = (k(self, 0x4000), k(self, 0x3FFF));
        let plain = self.s.m.cmp(c, pred::IULT, code, small);
        let units = self.s.m.bin(c, Bin::And, code, low14);
        let wide = self.s.m.bin(c, Bin::Shl, units, k8);
        let constant_len = self.s.m.select(c, plain, code, wide);
        let len = self.s.m.select(c, constant, constant_len, table_len);
        let expected = k(self, RECORD_TAG);
        let valid = self.s.m.cmp(c, pred::EQ, tag, expected);
        let len = self.s.m.select(c, valid, len, zero);
        let range = [lo, hi, len, word];
        self.record_ranges.insert(key, range);
        range
    }

    fn records_places_handle(&mut self) -> V {
        match self.records_places {
            Some(h) => h,
            None => {
                let entry = self.s.entry;
                let slot = self
                    .s
                    .m
                    .i32(super::shader::records() + 2 * super::shader::RECORDS_CHUNKS + 1);
                let h = self
                    .s
                    .heap_handle_at(entry, slot, false, false, (11, 0), true);
                self.records_places = Some(h);
                h
            }
        }
    }

    fn record_slot(&mut self, locator: V) -> V {
        use super::shader::{RECORD_PLACE_MIX, RECORD_PLACE_SHIFT, RECORD_SLOTS, RECORD_TAG};
        let key = (self.cur, locator);
        if let Some(&slot) = self.record_slots.get(&key) {
            return slot;
        }
        let [tag, first, second, _] = self.record_load(locator);
        let places = self.records_places_handle();
        let c = self.cur;
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let [ma, mb, mc, md, me, mf] = RECORD_PLACE_MIX.map(|v| k(self, v));
        let (k15, k16, k4, shift, zero) = (
            k(self, 15),
            k(self, 16),
            k(self, 4),
            k(self, RECORD_PLACE_SHIFT),
            k(self, 0),
        );
        let x = self.s.m.bin(c, Bin::Mul, first, ma);
        let t = self.s.m.bin(c, Bin::Mul, second, mb);
        let x = self.s.m.bin(c, Bin::Xor, x, t);
        let t = self.s.m.bin(c, Bin::LShr, x, k15);
        let x = self.s.m.bin(c, Bin::Xor, x, t);
        let x = self.s.m.bin(c, Bin::Mul, x, mc);
        let t = self.s.m.bin(c, Bin::LShr, first, k16);
        let y = self.s.m.bin(c, Bin::Xor, first, t);
        let y = self.s.m.bin(c, Bin::Mul, y, md);
        let t = self.s.m.bin(c, Bin::Mul, second, me);
        let y = self.s.m.bin(c, Bin::Add, y, t);
        let t = self.s.m.bin(c, Bin::LShr, y, k15);
        let y = self.s.m.bin(c, Bin::Xor, y, t);
        let y = self.s.m.bin(c, Bin::Mul, y, mf);
        let mut slot = zero;
        for hash in [x, y] {
            let place = self.s.m.bin(c, Bin::LShr, hash, shift);
            let at = self.s.m.bin(c, Bin::Shl, place, k4);
            let [held_first, held_second, held, _] = self.raw_words(places, at);
            let same = self.s.m.cmp(c, pred::EQ, held_first, first);
            let found = self.s.m.select(c, same, held, zero);
            let same = self.s.m.cmp(c, pred::EQ, held_second, second);
            let found = self.s.m.select(c, same, found, zero);
            slot = self.s.m.bin(c, Bin::Or, slot, found);
        }
        let slots = k(self, RECORD_SLOTS);
        let slot = self.s.m.bin(c, Bin::And, slot, slots);
        let expected = k(self, RECORD_TAG);
        let valid = self.s.m.cmp(c, pred::EQ, tag, expected);
        let slot = self.s.m.select(c, valid, slot, zero);
        self.record_slots.insert(key, slot);
        slot
    }

    fn record_handle(&mut self, locator: V, nonuniform: bool, props: (u32, u32)) -> Result<V, Why> {
        match props.0 & 0xFF {
            11 => {
                let [lo, hi, len, _] = self.record_range(locator);
                Ok(self.address_handle(lo, hi, Some(len), nonuniform, props.0 & 0xF000))
            }
            13 => Err("a constant buffer view read as one"),
            _ => {
                let c = self.cur;
                let slot = self.record_slot(locator);
                let twins = super::shader::record_twins();
                if twins != 0 && props.0 & 0xFF == 10 && props.1 == 0x405 {
                    let plane = self.s.m.i32(twins);
                    let twin = self.s.m.bin(c, Bin::Add, slot, plane);
                    return Ok(self
                        .s
                        .heap_handle_at(c, twin, false, nonuniform, props, true));
                }
                Ok(self
                    .s
                    .heap_handle_at(c, slot, false, nonuniform, props, false))
            }
        }
    }

    fn address_handle(&mut self, lo: V, hi: V, len: Option<V>, nonuniform: bool, access: u32) -> V {
        let (h, base) = self.address_view(lo, hi, nonuniform, access);
        self.based.insert(h, (base, len));
        h
    }

    fn address_view(&mut self, lo: V, hi: V, nonuniform: bool, access: u32) -> (V, V) {
        use super::shader::{RECORDS_CHUNKS, RECORDS_SPACE};
        let c = self.cur;
        let i32t = self.s.t.i32;
        let space = self.s.m.i32(RECORDS_SPACE);
        let t = self.s.m.bin(c, Bin::Sub, lo, space);
        let under = self.s.m.cmp(c, pred::IULT, lo, space);
        let borrow = self.s.m.cast(c, Cast::ZExt, under, i32t);
        let byte = self.s.m.i32(0xFF);
        let hi = self.s.m.bin(c, Bin::And, hi, byte);
        let hi = self.s.m.bin(c, Bin::Sub, hi, borrow);
        let (one, k31) = (self.s.m.i32(1), self.s.m.i32(31));
        let high = self.s.m.bin(c, Bin::Shl, hi, one);
        let low = self.s.m.bin(c, Bin::LShr, t, k31);
        let chunk = self.s.m.bin(c, Bin::Or, high, low);
        let last = self.s.m.i32(RECORDS_CHUNKS - 1);
        let chunk = self
            .s
            .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[chunk, last]);
        self.s.m.tag(chunk, Tag::Clamp);
        let written = access & 0x1000 != 0;
        let first = self
            .s
            .m
            .i32(super::shader::records() + if written { RECORDS_CHUNKS } else { 0 });
        let slot = self.s.m.bin(c, Bin::Add, chunk, first);
        let h = self
            .s
            .heap_handle_at(c, slot, false, nonuniform, (11 | access, 0), true);
        let within = self.s.m.i32(0x7FFF_FFFF);
        let base = self.s.m.bin(c, Bin::And, t, within);
        (h, base)
    }

    fn root_view(&mut self, slot: u8, written: bool) -> V {
        use super::shader::USER_ROOT_ADDRESS;
        let key = (self.cur, slot, written);
        if let Some(&h) = self.root_views.get(&key) {
            return h;
        }
        let lo = self.host_word(RootType::Other(USER_ROOT_ADDRESS), slot, 0);
        let hi = self.host_word(RootType::Other(USER_ROOT_ADDRESS + 1), slot, 0);
        let h = self.address_handle(lo, hi, None, false, if written { 0x1000 } else { 0 });
        self.root_views.insert(key, h);
        h
    }

    fn at(&mut self, h: V, off: V, bytes: u32) -> V {
        let Some(&(base, len)) = self.based.get(&h) else {
            return off;
        };
        let c = self.cur;
        let at = self.s.m.bin(c, Bin::Add, base, off);
        let Some(len) = len else {
            return at;
        };
        let reach = self.s.m.i32(bytes.max(1) - 1);
        let end = self.s.m.bin(c, Bin::Add, off, reach);
        let inside = self.s.m.cmp(c, pred::IULT, end, len);
        let outside = self.s.m.i32(0xFFFF_FFF0);
        self.s.m.select(c, inside, at, outside)
    }

    fn raw_twin(&mut self, src: &Source, index: V, sampler: bool, props: (u32, u32)) -> (V, bool) {
        // Raw and constant buffers (DXIL resource kinds 11 and 13).
        const RAW: u32 = 11;
        const CONSTANT: u32 = 13;
        let first = super::shader::raw_views();
        let picked = |leaf: &&Source| {
            let (Source::Loaded { load, .. } | Source::Fetched { load, .. }) = leaf else {
                return false;
            };
            self.scalar
                .get(load)
                .and_then(|a| self.x.native.layout.get(a.param))
                .is_some_and(|p| {
                    p.root == RootType::ResourceHeap
                        || (p.root == RootType::Table && props.0 & 0xFF == RAW)
                })
        };
        if first == 0
            || sampler
            || !matches!(props.0 & 0xFF, RAW | CONSTANT)
            || !src.leaves().iter().all(picked)
        {
            return (index, false);
        }
        let c = self.cur;
        let (last, first) = (self.s.m.i32(first - 1), self.s.m.i32(first));
        let i32t = self.s.t.i32;
        // (As `dx.op.binary` UMin, see `heap_handle`.)
        let index = self
            .s
            .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[index, last]);
        self.s.m.tag(index, Tag::Clamp);
        (self.s.m.bin(c, Bin::Or, index, first), true)
    }

    /// The heap index a descriptor phi picks. Each predecessor computes its
    /// heap index at its end and the join picks one with a phi; a
    /// predecessor whose descriptor is itself chosen by control flow (a
    /// phi of an earlier join, which dominates it) gives that join's phi,
    /// at most `depth` joins deep.
    fn descriptor_phi(
        &mut self,
        block: usize,
        args: &[Source],
        sampler: bool,
        depth: u32,
    ) -> Result<V, Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let p = self.x.p;
        let mut incoming = Vec::new();
        for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            let tail = self.tail[q].ok_or(WHY)?;
            let at = self.edges.get(&(q, block)).copied().unwrap_or(tail);
            let index = match arg {
                Source::Loaded { load, first } => {
                    let here = std::mem::replace(&mut self.cur, at);
                    let index = self.heap_index(*load, *first, sampler);
                    self.cur = here;
                    index?
                }
                Source::Phi {
                    block: inner,
                    args: inner_args,
                } if depth > 0 => self.descriptor_phi(*inner, inner_args, sampler, depth - 1)?,
                _ => return Err(WHY),
            };
            incoming.push((index, at));
        }
        let join = self.block[block].ok_or(WHY)?;
        let phi = self.s.m.phi(join, self.s.t.i32);
        self.s.m.set_phi(phi, incoming);
        Ok(phi)
    }

    /// Registers an immediate sampler constant and returns its slot index: a
    /// constant used with and without comparison takes one slot for each.
    fn register_sampler(&mut self, words: &[u32], cmp: bool) -> Result<u32, Why> {
        let words: [u32; 4] = words
            .get(..4)
            .and_then(|w| w.try_into().ok())
            .ok_or("a sampler constant")?;
        let slot = self
            .samplers
            .iter()
            .enumerate()
            .position(|(n, w)| *w == words && (self.s.cmp_samplers >> n & 1 != 0) == cmp);
        let n = match slot {
            Some(n) => n,
            None => {
                let n = self.samplers.len();
                if n >= u64::BITS as usize {
                    return Err("more than 64 immediate sampler slots");
                }
                self.samplers.push(words);
                self.s.cmp_samplers |= u64::from(cmp) << n;
                n
            }
        };
        Ok(n as u32)
    }

    /// Resolves a control-flow phi of immediate sampler constants into either a
    /// single static sampler register (`One`) or a uniform `i32` phi index over
    /// `regs` (`Many`) for branch dispatch at the sample site.
    fn sampler_phi_choice(
        &mut self,
        block: usize,
        args: &[Source],
        cmp: bool,
        depth: u32,
    ) -> Result<(Option<V>, Vec<u32>), Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let mut distinct: Vec<[u32; 4]> = Vec::new();
        self.collect_constant_samplers(block, args, depth, &mut distinct)?;
        if distinct.is_empty() {
            return Err(WHY);
        }
        let mut regs = Vec::with_capacity(distinct.len());
        for w in &distinct {
            regs.push(self.register_sampler(w, cmp)?);
        }
        if regs.len() == 1 {
            return Ok((None, regs));
        }
        let idx = self.sampler_index_phi(block, args, 0, &distinct, depth)?;
        Ok((Some(idx), regs))
    }

    fn collect_constant_samplers(
        &self,
        block: usize,
        args: &[Source],
        depth: u32,
        distinct: &mut Vec<[u32; 4]>,
    ) -> Result<(), Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let p = self.x.p;
        for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            match arg {
                Source::Constant(w) if w.len() >= 4 => {
                    let k: [u32; 4] = w[..4].try_into().unwrap();
                    if !distinct.contains(&k) {
                        distinct.push(k);
                    }
                }
                Source::Phi {
                    block: inner,
                    args: inner_args,
                } if depth > 0 => {
                    self.collect_constant_samplers(*inner, inner_args, depth - 1, distinct)?;
                }
                _ => return Err(WHY),
            }
        }
        Ok(())
    }

    fn sampler_index_phi(
        &mut self,
        block: usize,
        args: &[Source],
        lower: u32,
        distinct: &[[u32; 4]],
        depth: u32,
    ) -> Result<V, Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let p = self.x.p;
        let mut incoming = Vec::new();
        for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            let tail = self.tail[q].ok_or(WHY)?;
            let at = self.edges.get(&(q, block)).copied().unwrap_or(tail);
            let idx = match arg {
                Source::Constant(w) if w.len() >= 4 => {
                    let k: [u32; 4] = w[..4].try_into().unwrap();
                    let pos = distinct.iter().position(|d| *d == k).ok_or(WHY)? as u32;
                    self.s.m.i32(lower + pos)
                }
                Source::Phi {
                    block: inner,
                    args: inner_args,
                } if depth > 0 => {
                    self.sampler_index_phi(*inner, inner_args, lower, distinct, depth - 1)?
                }
                _ => return Err(WHY),
            };
            incoming.push((idx, at));
        }
        let join = self.block[block].ok_or(WHY)?;
        let phi = self.s.m.phi(join, self.s.t.i32);
        self.s.m.set_phi(phi, incoming);
        Ok(phi)
    }

    /// The bytes per element of the buffer view `src` names, if the program
    /// picks it from the view heap at an index it computes (root type
    /// `ResourceHeap`): read from the host's table by heap slot in the
    /// current block.
    fn slot_stride(&mut self, src: &Source) -> Result<Option<V>, Why> {
        let word = self.slot_word(src, false)?;
        Ok(word.map(|word| {
            let bits = self.s.m.i32(super::shader::VIEW_STRIDE_BITS);
            self.s.m.bin(self.cur, Bin::And, word, bits)
        }))
    }

    /// Whether the typed buffer view `src` names is one of an integer format,
    fn integer_view(&mut self, src: &Source) -> Result<Option<(V, V)>, Why> {
        let Some(word) = self.slot_word(src, true)? else {
            return Ok(None);
        };
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let [int, signed] = [super::shader::VIEW_INTEGER, super::shader::VIEW_SIGNED].map(|bit| {
            let bit = self.s.m.i32(bit);
            let x = self.s.m.bin(c, Bin::And, word, bit);
            self.s.m.cmp(c, pred::NE, x, zero)
        });
        Ok(Some((int, signed)))
    }

    /// The host's word for the buffer view `src` names: its stride and
    fn slot_word(&mut self, src: &Source, tables: bool) -> Result<Option<V>, Why> {
        let Source::Loaded { load, first } = src else {
            return Ok(None);
        };
        let heap = self
            .scalar
            .get(load)
            .and_then(|a| self.x.native.layout.get(a.param))
            .is_some_and(|p| {
                p.root == RootType::ResourceHeap || (tables && p.root == RootType::Table)
            });
        if !heap {
            return Ok(None);
        }
        let key = (self.cur, *load, *first);
        if let Some(&v) = self.strides.get(&key) {
            return Ok(Some(v));
        }
        let c = self.cur;
        let slot = self.heap_index(*load, *first, false)?;
        if super::shader::records() != 0 {
            let v = self.record_range(slot)[3];
            self.strides.insert(key, v);
            return Ok(Some(v));
        }
        // Inside the table whatever the index (lanes that do not run
        // compute one too): a root view has no bounds of its own.
        let last = self.s.m.i32(super::shader::SLOT_STRIDES_COUNT - 1);
        let i32t = self.s.t.i32;
        let slot = self
            .s
            .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[slot, last]);
        self.s.m.tag(slot, Tag::Clamp);
        let two = self.s.m.i32(2);
        let byte = self.s.m.bin(c, Bin::Shl, slot, two);
        let h = self.s.root_srv_handle(super::shader::SLOT_STRIDES);
        let iu = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, byte, iu, mask, align],
        );
        let f = self.s.m.extract(c, r, 0);
        let v = self.as_int(f);
        self.strides.insert(key, v);
        Ok(Some(v))
    }

    /// The heap index of a descriptor that may differ between lanes,
    /// computed in the current block (or, chosen by control flow, at the
    /// join).
    fn lane_heap_index(&mut self, src: &Source, sampler: bool) -> Result<V, Why> {
        match src {
            Source::Loaded { load, first } => self.heap_index(*load, *first, sampler),
            Source::Fetched { load, first } => self.fetched_index(*load, *first, sampler),
            Source::Lanes { mask, args } | Source::Select { scc: mask, args } => {
                let [a, b] = &args[..] else {
                    return Err("a descriptor chosen per lane");
                };
                let cond = if matches!(src, Source::Lanes { .. }) {
                    let &m = self
                        .x
                        .st
                        .masks
                        .get(mask)
                        .ok_or("a descriptor chosen per lane by an untracked mask")?;
                    self.boolean(m, self.cur)?
                } else {
                    match self.get(*mask)? {
                        Val::Bit(x) => x,
                        _ => return Err("SCC without a value"),
                    }
                };
                let set = self.lane_heap_index(a, sampler)?;
                let clear = self.lane_heap_index(b, sampler)?;
                Ok(self.s.m.select(self.cur, cond, set, clear))
            }
            Source::LanePhi { block, args } => {
                // Each predecessor computes its heap index at its end (what
                // it reads is there: the dwords are, on that edge); the join
                // picks the one of the edge the lane came by. An edge no
                // lane reading it takes gives index 0.
                let join =
                    self.block[*block].ok_or("a per-lane descriptor chosen by control flow")?;
                let mut incoming = Vec::new();
                for (&q, arg) in self.x.p.blocks[*block].preds.iter().zip(args) {
                    if self.block[q].is_none() {
                        continue;
                    }
                    let tail =
                        self.tail[q].ok_or("a per-lane descriptor joined from a later block")?;
                    let at = self.edges.get(&(q, *block)).copied().unwrap_or(tail);
                    let index = match arg {
                        Some(arg) => {
                            let here = std::mem::replace(&mut self.cur, at);
                            let index = self.lane_heap_index(arg, sampler);
                            self.cur = here;
                            index?
                        }
                        None => self.s.m.i32(0),
                    };
                    incoming.push((index, at));
                }
                let phi = self.s.m.phi(join, self.s.t.i32);
                self.s.m.set_phi(phi, incoming);
                Ok(phi)
            }
            _ => Err("a per-lane descriptor from neither a heap load nor a choice of them"),
        }
    }

    /// The heap index of the descriptor at dword `first` of what the global
    /// load at `load` reads, in each lane: its address (base plus offsets)
    /// over the descriptor size.
    fn fetched_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
        const WHY: Why = "a per-lane descriptor load";
        let a = *self
            .scalar
            .get(&load)
            .ok_or("an untracked descriptor load")?;
        let from_memory =
            a.param == crate::resource::MEMORY && a.offset == crate::resource::MEMORY_LOADED;
        match self.x.native.layout.get(a.param).map(|p| p.root) {
            Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {}
            _ if from_memory => {}
            _ => return Err("a descriptor outside the heaps"),
        }
        let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
        let Fields::Flat {
            addr: Some(Operand::Vector { reg, .. }),
            saddr,
            offset,
            ..
        } = li.fields
        else {
            return Err(WHY);
        };
        let c = self.cur;
        // The low dword of the address: SGPR base plus VGPR offset, or the
        // VGPR pair's low half (heap addresses fit in 32 bits).
        let mut at = self.i32_of(li.read(Reg::V(reg)).ok_or(WHY)?)?;
        if let Some(Operand::Scalar { code, .. }) = saddr
            && code != NULL
        {
            let base = self.i32_of(li.read(Reg::S(code)).ok_or(WHY)?)?;
            at = self.s.m.bin(c, Bin::Add, base, at);
        }
        let k = self
            .s
            .m
            .i32((offset as i32 as u32).wrapping_add(4 * u32::from(first)));
        at = self.s.m.bin(c, Bin::Add, at, k);
        if super::shader::records() != 0 && !sampler {
            if from_memory {
                let space = self.s.m.i32(super::shader::RECORDS_SPACE);
                at = self.s.m.bin(c, Bin::Sub, at, space);
            }
            let whole = self.s.m.i32(!31);
            return Ok(self.s.m.bin(c, Bin::And, at, whole));
        }
        if from_memory {
            at = self.less_heap_start(at, sampler);
        }
        let shift = self.s.m.i32(if sampler { 4 } else { 5 });
        Ok(self.s.m.bin(c, Bin::LShr, at, shift))
    }

    /// The heap index of the descriptor at dword `first` of what the scalar
    /// load at `load` reads, computed in the current block.
    fn heap_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
        let a = *self
            .scalar
            .get(&load)
            .ok_or("an untracked descriptor load")?;
        // From memory: an address the code read from data, a console
        // address in the heap (`USER_VIEW_HEAP_START`).
        let from_memory =
            a.param == crate::resource::MEMORY && a.offset == crate::resource::MEMORY_LOADED;
        match self.x.native.layout.get(a.param).map(|p| p.root) {
            Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {}
            _ if from_memory => {}
            r => {
                if crate::envs::var_os("VICTORY_WHY_OUTSIDE").is_some() {
                    eprintln!(
                        "OUTSIDE at {:?} {} {:?} root {:?} layout {:?}",
                        load,
                        self.x.p.blocks[load.0].insts[load.1].name(),
                        a,
                        r,
                        self.x
                            .native
                            .layout
                            .iter()
                            .map(|p| (p.root, p.slot, p.user_data, p.sgprs))
                            .collect::<Vec<_>>()
                    );
                }
                return Err("a descriptor outside the heaps");
            }
        }
        let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
        let Fields::Smem {
            base,
            offset,
            soffset,
            ..
        } = &li.fields
        else {
            return Err("a descriptor load");
        };
        let Operand::Scalar { code, .. } = *base else {
            return Err("a descriptor load");
        };
        let c = self.cur;
        let base = li.read(Reg::S(code)).ok_or("a descriptor load")?;
        let mut addr = self.i32_of(base)?;
        let k = self
            .s
            .m
            .i32((*offset as u32).wrapping_add(4 * u32::from(first)));
        addr = self.s.m.bin(c, Bin::Add, addr, k);
        if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
            let so = self.operand(li, soffset)?;
            addr = self.s.m.bin(c, Bin::Add, addr, so);
        }
        if super::shader::records() != 0 && !sampler {
            if from_memory {
                let space = self.s.m.i32(super::shader::RECORDS_SPACE);
                addr = self.s.m.bin(c, Bin::Sub, addr, space);
            }
            let whole = self.s.m.i32(!31);
            return Ok(self.s.m.bin(c, Bin::And, addr, whole));
        }
        if from_memory {
            addr = self.less_heap_start(addr, sampler);
        }
        let shift = self.s.m.i32(if sampler { 4 } else { 5 });
        Ok(self.s.m.bin(c, Bin::LShr, addr, shift))
    }

    /// `addr` (a console address in a heap) less that heap's console start:
    /// its byte offset in the heap.
    fn less_heap_start(&mut self, addr: V, sampler: bool) -> V {
        use super::shader::{USER_SAMPLER_HEAP_START, USER_VIEW_HEAP_START};
        let kind = if sampler {
            USER_SAMPLER_HEAP_START
        } else {
            USER_VIEW_HEAP_START
        };
        let start = self.host_word(RootType::Other(kind), 0, 0);
        self.s.m.bin(self.cur, Bin::Sub, addr, start)
    }

    fn valu(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        if self.x.res.waterfall.compares.contains(&(b, i)) {
            // The first lane's dwords of a waterfall loop are each lane's
            // own (see `resource::Waterfall`).
            self.lane(inst, Some(true));
            return Ok(());
        }
        // One lane of a VGPR a whole-wave section left.
        if name == "v_readlane_b32"
            && let Some(&(_, w)) = inst.writes.first()
            && let Some(sh) = self.idx.sections.get(&b).and_then(|s| {
                s.iter()
                    .filter(|s| s.1.end < i)
                    .find_map(|s| s.1.reads.get(&w).copied())
            })
        {
            let x = self.shape(sh, false)?;
            self.vals.insert(w, Val::I32(x));
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("v_cmp_").or(name.strip_prefix("v_cmpx_")) {
            // With DPP: src0 read from the lane DPP names (the same `dpp` as
            // every other DPP VALU op, through `src0`); only where every lane
            // writes its bit (no row or bank mask leaving lanes out).
            if v.dpp.is_some() && crate::envs::var_os("VICTORY_WHY_DPP").is_some() {
                eprintln!(
                    "WHY-DPP compare at {:#x} {} words {:08x?} dpp {:?}",
                    inst.machine.offset,
                    inst.name(),
                    inst.machine.words,
                    v.dpp
                );
            }
            let r = match v.dpp {
                Some(d) => match self.dpp(inst, d) {
                    Ok((x, None)) => {
                        self.src0 = Some(x);
                        let r = self.compare(inst, rest);
                        self.src0 = None;
                        r
                    }
                    Ok((_, Some(_))) => Err("a compare with DPP"),
                    Err(why) => Err(why),
                },
                None => self.compare(inst, rest),
            };
            if let Err(why) = r {
                for &(_, w) in &inst.writes {
                    self.lane_fail.insert(w, why);
                }
            }
            return r;
        }
        let mut guard = self.guard(b, i)?;
        if let Some(d) = v.dpp {
            let (x, enable) = self.dpp(inst, d)?;
            guard = match (guard, enable) {
                (Some(g), Some(e)) => Some(self.s.m.bin(self.cur, Bin::And, g, e)),
                (g, e) => g.or(e),
            };
            self.src0 = Some(x);
        }
        let r = self.valu_op(inst, guard);
        self.src0 = None;
        r
    }

    /// DPP: src0 as read from another lane, and which lanes write their
    /// result (none: all).
    fn dpp(&mut self, inst: &Inst, dpp: Dpp) -> Result<(V, Option<V>), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let Some(&Operand::Vector { reg, .. }) = v.src.first() else {
            return Err("a DPP operand");
        };
        let x = self.i32_of(inst.read(Reg::V(reg)).ok_or("a DPP operand")?)?;
        // Quad permutations and DPP8 stay in groups the pixel layout shares.
        let quad = matches!(dpp, Dpp::Row { ctrl: 0..=0xFF, .. });
        let mesh_quad = self.s.mesh.is_some() && quad;
        if !mesh_quad {
            self.cross_lane(quad)?;
        }
        let c = self.cur;
        let lane = self.lane_index();
        let k = |l: &mut Self, n: u32| l.s.m.i32(n);
        let (sixteen_mask, low) = (k(self, !15), k(self, 15));
        let row = self.s.m.bin(c, Bin::And, lane, sixteen_mask);
        let pos = self.s.m.bin(c, Bin::And, lane, low);
        // Source lane, and whether it lies in the row.
        let (src, mut inside, masks, zero, fi) = match dpp {
            Dpp::Lanes { sel, fi } => {
                let (seven, not7, three) = (k(self, 7), k(self, !7), k(self, 3));
                let p = self.s.m.bin(c, Bin::And, lane, seven);
                let sh = self.s.m.bin(c, Bin::Mul, p, three);
                let sel = k(self, sel);
                let pick = self.s.m.bin(c, Bin::LShr, sel, sh);
                let pick = self.s.m.bin(c, Bin::And, pick, seven);
                let base = self.s.m.bin(c, Bin::And, lane, not7);
                (self.s.m.bin(c, Bin::Or, base, pick), None, None, false, fi)
            }
            Dpp::Row {
                ctrl,
                row_mask,
                bank_mask,
                bound_ctrl,
                fi,
            } => {
                let n = u32::from(ctrl & 15);
                let (src, inside) = match ctrl {
                    0..=0xFF => {
                        let (three, one, not3) = (k(self, 3), k(self, 1), k(self, !3));
                        let p = self.s.m.bin(c, Bin::And, lane, three);
                        let sh = self.s.m.bin(c, Bin::Shl, p, one);
                        let perm = k(self, u32::from(ctrl));
                        let pick = self.s.m.bin(c, Bin::LShr, perm, sh);
                        let pick = self.s.m.bin(c, Bin::And, pick, three);
                        let base = self.s.m.bin(c, Bin::And, lane, not3);
                        (self.s.m.bin(c, Bin::Or, base, pick), None)
                    }
                    0x101..=0x10F | 0x111..=0x11F => {
                        let nn = k(self, n);
                        let left = ctrl < 0x110;
                        let (op, p) = if left {
                            (Bin::Add, pred::IULT)
                        } else {
                            (Bin::Sub, pred::IUGE)
                        };
                        let s = self.s.m.bin(c, op, lane, nn);
                        // Left: pos + n < 16; right: pos >= n.
                        let bound = if left { k(self, 16 - n) } else { nn };
                        (s, Some(self.s.m.cmp(c, p, pos, bound)))
                    }
                    0x121..=0x12F => {
                        let nn = k(self, n);
                        let t = self.s.m.bin(c, Bin::Sub, pos, nn);
                        let t = self.s.m.bin(c, Bin::And, t, low);
                        (self.s.m.bin(c, Bin::Or, row, t), None)
                    }
                    0x140 | 0x141 => {
                        let m = k(self, if ctrl == 0x140 { 15 } else { 7 });
                        let t = self.s.m.bin(c, Bin::Xor, lane, m);
                        (t, None)
                    }
                    0x150..=0x15F => {
                        let nn = k(self, n);
                        (self.s.m.bin(c, Bin::Or, row, nn), None)
                    }
                    0x160..=0x16F => {
                        let nn = k(self, n);
                        (self.s.m.bin(c, Bin::Xor, lane, nn), None)
                    }
                    _ => return Err("a DPP lane pattern"),
                };
                let masks = (row_mask != 0xF || bank_mask != 0xF).then_some((row_mask, bank_mask));
                (src, inside, masks, bound_ctrl, fi)
            }
        };
        let safe_src = match inside {
            Some(ok) => self.s.m.select(c, ok, src, lane),
            None => src,
        };
        let mut r = if mesh_quad {
            self.quad_pick(x, src)
        } else if let Dpp::Row { ctrl, .. } = dpp
            && self.helpers_read(quad)
        {
            self.quad_read(x, [0, 1, 2, 3].map(|i| (ctrl >> (2 * i) & 3) as u8))
        } else {
            self.read_lane(x, safe_src)
        };
        if !fi && let Some(a) = self.partial_active {
            // Unlaunched tail lanes are EXEC-off on RDNA 2; with FI=0, reading
            // one acts like an out-of-bounds read (0 if bound_ctrl, else skip).
            let launched = self.lane_active(a, safe_src);
            inside = Some(match inside {
                Some(ok) => self.s.m.bin(c, Bin::And, ok, launched),
                None => launched,
            });
        }
        let mut enable = None;
        if let Some(inside) = inside {
            if zero {
                let z = k(self, 0);
                r = self.s.m.select(c, inside, r, z);
            } else {
                enable = Some(inside);
            }
        }
        if let Some((rows, banks)) = masks {
            // Row (16 lanes) and bank (4 lanes of a row) write masks.
            let (four, two, three) = (k(self, 4), k(self, 2), k(self, 3));
            let ri = self.s.m.bin(c, Bin::LShr, lane, four);
            let ri = self.s.m.bin(c, Bin::And, ri, three);
            let bi = self.s.m.bin(c, Bin::LShr, lane, two);
            let bi = self.s.m.bin(c, Bin::And, bi, three);
            let (rm, bm) = (k(self, u32::from(rows)), k(self, u32::from(banks)));
            let rb = self.s.m.bin(c, Bin::LShr, rm, ri);
            let bb = self.s.m.bin(c, Bin::LShr, bm, bi);
            let both = self.s.m.bin(c, Bin::And, rb, bb);
            let (one, z) = (k(self, 1), k(self, 0));
            let both = self.s.m.bin(c, Bin::And, both, one);
            let on = self.s.m.cmp(c, pred::NE, both, z);
            enable = Some(match enable {
                Some(e) => self.s.m.bin(c, Bin::And, e, on),
                None => on,
            });
        }
        Ok((r, enable))
    }

    fn valu_op(&mut self, inst: &Inst, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        let c = self.cur;
        let f = |l: &mut Self, k| l.fsrc(inst, k);
        let s = |l: &mut Self, k| l.src(inst, k);
        let float = |l: &mut Self, r: V| l.write_f(inst, r, guard);
        let int = |l: &mut Self, r: V| l.write_i(inst, r, guard);
        if let Some(r) = self.valu16(inst, name, guard) {
            return r;
        }
        if let Some(op) = name.strip_prefix("v_pk_") {
            return self.packed16(inst, op, guard);
        }
        match name {
            "v_mad_u64_u32" => {
                // a * b + c, c and the result 64 bits wide; the carry out
                // of the sum is this lane's bit of the mask it names.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let x = self.src64(inst, 2)?;
                let i64t = self.s.m.int(64);
                self.s.flags |= flags::INT64;
                let a = self.s.m.cast(c, Cast::ZExt, a, i64t);
                let b = self.s.m.cast(c, Cast::ZExt, b, i64t);
                let product = self.s.m.bin(c, Bin::Mul, a, b);
                let r = self.s.m.bin(c, Bin::Add, product, x);
                let carry = self.s.m.cmp(c, pred::IULT, r, x);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                let (lo, hi) = self.split64(r);
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, carry);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_mad_i64_i32" => {
                // a * b + c with a and b signed 32 bits, c and the result 64
                // bits wide. The carry out is not modelled: a program that
                // reads it is refused, as for any lane mask read as data.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let x = self.src64(inst, 2)?;
                let i64t = self.s.m.int(64);
                self.s.flags |= flags::INT64;
                let a = self.s.m.cast(c, Cast::SExt, a, i64t);
                let b = self.s.m.cast(c, Cast::SExt, b, i64t);
                let product = self.s.m.bin(c, Bin::Mul, a, b);
                let r = self.s.m.bin(c, Bin::Add, product, x);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                let (lo, hi) = self.split64(r);
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("the carry of a signed multiply-add"));
                }
                Ok(())
            }
            "v_lshlrev_b64" | "v_lshrrev_b64" | "v_ashrrev_i64" => {
                let n = s(self, 0)?;
                let x = self.src64(inst, 1)?;
                let i64t = self.s.m.int(64);
                let k63 = self.s.m.i32(63);
                let n = self.s.m.bin(c, Bin::And, n, k63);
                let n = self.s.m.cast(c, Cast::ZExt, n, i64t);
                let op = match name {
                    "v_lshlrev_b64" => Bin::Shl,
                    "v_lshrrev_b64" => Bin::LShr,
                    _ => Bin::AShr,
                };
                let r = self.s.m.bin(c, op, x, n);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                let (lo, hi) = self.split64(r);
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                Ok(())
            }
            "v_cubeid_f32" | "v_cubesc_f32" | "v_cubetc_f32" | "v_cubema_f32" => {
                // Cube-map face coordinates (AMD's ISA): the major axis is z
                // when |z| >= |x| and |z| >= |y|, else y when |y| >= |x|,
                // else x.
                let (x, y, z) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (ax, ay, az) = (self.unary(6, x), self.unary(6, y), self.unary(6, z));
                let zx = self.s.m.cmp(c, pred::OGE, az, ax);
                let zy = self.s.m.cmp(c, pred::OGE, az, ay);
                let zmaj = self.s.m.bin(c, Bin::And, zx, zy);
                let ymaj = self.s.m.cmp(c, pred::OGE, ay, ax);
                let zero = self.s.m.f32(0);
                let neg = |l: &mut Self, v: V| l.s.m.cmp(c, pred::OLT, v, zero);
                let minus = |l: &mut Self, v: V| {
                    let z = l.s.m.f32(0x8000_0000);
                    l.s.m.bin(c, Bin::Sub, z, v)
                };
                let pick = |l: &mut Self, zv: V, yv: V, xv: V| {
                    let t = l.s.m.select(c, ymaj, yv, xv);
                    l.s.m.select(c, zmaj, zv, t)
                };
                let r = match name {
                    "v_cubeid_f32" => {
                        let k = |l: &mut Self, v: f32| l.s.m.f32(v.to_bits());
                        let (nz, ny, nx) = (neg(self, z), neg(self, y), neg(self, x));
                        let (f5, f4, f3, f2, f1, f0) = (
                            k(self, 5.0),
                            k(self, 4.0),
                            k(self, 3.0),
                            k(self, 2.0),
                            k(self, 1.0),
                            k(self, 0.0),
                        );
                        let zf = self.s.m.select(c, nz, f5, f4);
                        let yf = self.s.m.select(c, ny, f3, f2);
                        let xf = self.s.m.select(c, nx, f1, f0);
                        pick(self, zf, yf, xf)
                    }
                    "v_cubesc_f32" => {
                        let (nz, nx) = (neg(self, z), neg(self, x));
                        let (mx, mz) = (minus(self, x), minus(self, z));
                        let zf = self.s.m.select(c, nz, mx, x);
                        let xf = self.s.m.select(c, nx, z, mz);
                        pick(self, zf, x, xf)
                    }
                    "v_cubetc_f32" => {
                        let ny = neg(self, y);
                        let (my, mz) = (minus(self, y), minus(self, z));
                        let yf = self.s.m.select(c, ny, mz, z);
                        pick(self, my, yf, my)
                    }
                    _ => {
                        let t = pick(self, z, y, x);
                        let two = self.s.m.f32(2.0f32.to_bits());
                        self.s.m.bin(c, Bin::Mul, t, two)
                    }
                };
                float(self, r)
            }
            "v_movrels_b32" | "v_movreld_b32" | "v_movrelsd_b32" => {
                // M0 indexes the source (movrels), the destination (movreld)
                // or both, from the encoded register up to the program's
                // VGPR count (the registers the instruction reads or writes).
                let m0 = self.i32_of(inst.read(Reg::S(crate::ir::M0)).ok_or("M0")?)?;
                let (
                    Some(&Operand::Vector { reg: sreg, .. }),
                    Some(Operand::Vector { reg: dreg, .. }),
                ) = (v.src.first(), v.dst)
                else {
                    return Err("an M0-relative move");
                };
                let indexed_src = name != "v_movreld_b32";
                let value = if indexed_src {
                    let mut r = self.s.m.i32(0);
                    for k in 0..=255u8.saturating_sub(sreg) {
                        let Some(x) = inst.read(Reg::V(sreg + k)) else {
                            break;
                        };
                        let x = self.i32_of(x)?;
                        let kk = self.s.m.i32(u32::from(k));
                        let is = self.s.m.cmp(c, pred::EQ, m0, kk);
                        r = self.s.m.select(c, is, x, r);
                    }
                    r
                } else {
                    s(self, 0)?
                };
                if name == "v_movrels_b32" {
                    return int(self, value);
                }
                for k in 0..=255u8.saturating_sub(dreg) {
                    let Some(_) = inst.write(Reg::V(dreg + k)) else {
                        break;
                    };
                    let old = match inst.read(Reg::V(dreg + k)) {
                        Some(o) => self.i32_of(o)?,
                        None => self.s.m.i32(0),
                    };
                    let kk = self.s.m.i32(u32::from(k));
                    let is = self.s.m.cmp(c, pred::EQ, m0, kk);
                    let x = self.s.m.select(c, is, value, old);
                    self.write_placed(inst, Reg::V(dreg + k), x, guard);
                }
                Ok(())
            }
            "v_swap_b32" => {
                let (
                    Some(&Operand::Vector { reg: sreg, .. }),
                    Some(Operand::Vector { reg: dreg, .. }),
                ) = (v.src.first(), v.dst)
                else {
                    return Err("v_swap_b32");
                };
                let a = self.i32_of(inst.read(Reg::V(dreg)).ok_or("v_swap_b32")?)?;
                let b = self.i32_of(inst.read(Reg::V(sreg)).ok_or("v_swap_b32")?)?;
                self.write_placed(inst, Reg::V(dreg), b, guard);
                if dreg != sreg {
                    self.write_placed(inst, Reg::V(sreg), a, guard);
                }
                Ok(())
            }
            "v_ffbh_u32" | "v_ffbh_i32" => {
                // Counted from the top bit, -1 when none (DXIL's too).
                let a = s(self, 0)?;
                let op = if name == "v_ffbh_u32" { 33 } else { 34 };
                let r = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, op, &[a]);
                int(self, r)
            }
            "v_dot4c_i32_i8" => {
                // D += the dot product of four signed bytes, wrapping: DXIL's
                // Dot4AddI8Packed.
                let (a, bb) = (s(self, 0)?, s(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let acc = self.i32_of(inst.read(Reg::V(reg)).ok_or("an accumulator")?)?;
                let i32_ty = self.s.t.i32;
                let r = self.s.op(
                    c,
                    "dot4AddPacked.i32",
                    Attr::ReadNone,
                    i32_ty,
                    163,
                    &[acc, a, bb],
                );
                int(self, r)
            }
            "v_dot4_i32_i8" => {
                // VOP3P: op_sel picks the half each multiplicand's low half
                // reads, op_sel_hi its high half's; the accumulator is read
                // whole (as AMD's compilers fold constants into it).
                if v.clamp || v.neg_hi != 0 {
                    return Err("a saturating or negated dot product");
                }
                let mut xs = Vec::new();
                for k in 0..2 {
                    let x = s(self, k)?;
                    let (lo, hi) = (v.opsel >> k & 1 != 0, v.opsel_hi >> k & 1 != 0);
                    if (lo, hi) == (false, true) {
                        xs.push(x);
                        continue;
                    }
                    let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
                    let top = self.s.m.bin(c, Bin::LShr, x, k16);
                    let bottom = self.s.m.bin(c, Bin::And, x, low);
                    let hi = self
                        .s
                        .m
                        .bin(c, Bin::Shl, if hi { top } else { bottom }, k16);
                    xs.push(self.s.m.bin(c, Bin::Or, if lo { top } else { bottom }, hi));
                }
                let acc = s(self, 2)?;
                let i32_ty = self.s.t.i32;
                let r = self.s.op(
                    c,
                    "dot4AddPacked.i32",
                    Attr::ReadNone,
                    i32_ty,
                    163,
                    &[acc, xs[0], xs[1]],
                );
                int(self, r)
            }
            "v_mov_b32" => {
                if v.abs != 0 || v.neg != 0 || v.clamp || v.omod != 0 {
                    let a = f(self, 0)?;
                    return float(self, a);
                }
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_ldexp_f32" => {
                // x * 2^n, exact as the hardware's (no rounding but at the
                // range's ends): 2^n built from exponent bits, as three
                // factors so each is a normal float (n clamped to +-252:
                // past it any float is infinite or zero already).
                let (a, n) = (f(self, 0)?, s(self, 1)?);
                let i32t = self.s.t.i32;
                let (lo, hi) = (self.s.m.i32((-252i32) as u32), self.s.m.i32(252));
                let n = self
                    .s
                    .op(c, "binary.i32", Attr::ReadNone, i32t, 37, &[n, lo]);
                let n = self
                    .s
                    .op(c, "binary.i32", Attr::ReadNone, i32t, 38, &[n, hi]);
                let k2 = self.s.m.i32(2);
                let quarter = self.s.m.bin(c, Bin::AShr, n, k2);
                let k1 = self.s.m.i32(1);
                let twice = self.s.m.bin(c, Bin::Shl, quarter, k1);
                let rest = self.s.m.bin(c, Bin::Sub, n, twice);
                let pow = |l: &mut Self, e: V| {
                    let k127 = l.s.m.i32(127);
                    let k23 = l.s.m.i32(23);
                    let b = l.s.m.bin(c, Bin::Add, e, k127);
                    let b = l.s.m.bin(c, Bin::Shl, b, k23);
                    l.as_float(b)
                };
                let (p1, p3) = (pow(self, quarter), pow(self, rest));
                let r = self.s.m.bin(c, Bin::Mul, a, p1);
                let r = self.s.m.bin(c, Bin::Mul, r, p1);
                let r = self.s.m.bin(c, Bin::Mul, r, p3);
                float(self, r)
            }
            "v_add_f32" | "v_sub_f32" | "v_subrev_f32" | "v_mul_f32" | "v_mul_legacy_f32"
            | "v_max_f32" | "v_min_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let r = match name {
                    "v_add_f32" => self.s.m.bin(c, Bin::Add, a, bb),
                    "v_sub_f32" => self.s.m.bin(c, Bin::Sub, a, bb),
                    "v_subrev_f32" => self.s.m.bin(c, Bin::Sub, bb, a),
                    "v_mul_f32" => self.s.m.bin(c, Bin::Mul, a, bb),
                    "v_mul_legacy_f32" => self.legacy_mul(a, bb),
                    "v_max_f32" => self.max_min(true, a, bb),
                    _ => self.max_min(false, a, bb),
                };
                float(self, r)
            }
            "v_fma_f32" | "v_fmaak_f32" | "v_fmamk_f32" => {
                // shortcut: DXIL has no fused f32 multiply-add; FMad lets the driver fuse.
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let r = self.fmad(a, bb, cc);
                float(self, r)
            }
            "v_div_scale_f32" => {
                // RDNA2 ISA: src0 = value to scale, src1 = denominator, src2 = numerator.
                let (a, den, num) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (ai, ni, di) = (self.as_int(a), self.as_int(num), self.as_int(den));
                let (k23, k255, kabs) = (
                    self.s.m.i32(23),
                    self.s.m.i32(0xFF),
                    self.s.m.i32(0x7FFF_FFFF),
                );
                let (zero, k23_exp, k232_exp, k96) = (
                    self.s.m.i32(0),
                    self.s.m.i32(23),
                    self.s.m.i32(232),
                    self.s.m.i32(96),
                );
                let exp_of = |l: &mut Self, x: V| {
                    let s = l.s.m.bin(c, Bin::LShr, x, k23);
                    l.s.m.bin(c, Bin::And, s, k255)
                };
                let (e1, e2) = (exp_of(self, ni), exp_of(self, di));
                let n_abs = self.s.m.bin(c, Bin::And, ni, kabs);
                let d_abs = self.s.m.bin(c, Bin::And, di, kabs);
                let z1 = self.s.m.cmp(c, pred::EQ, n_abs, zero);
                let z2 = self.s.m.cmp(c, pred::EQ, d_abs, zero);
                let any_zero = self.s.m.bin(c, Bin::Or, z1, z2);
                let special = {
                    let s1 = self.s.m.cmp(c, pred::EQ, e1, k255);
                    let s2 = self.s.m.cmp(c, pred::EQ, e2, k255);
                    let a12 = self.s.m.bin(c, Bin::Or, s1, s2);
                    self.s.m.bin(c, Bin::Or, a12, any_zero)
                };
                let is_den = self.s.m.cmp(c, pred::EQ, ai, di);
                let diff = self.s.m.bin(c, Bin::Sub, e2, e1);
                let den_tiny = self.s.m.cmp(c, pred::IULE, e2, k23_exp);
                let den_huge = self.s.m.cmp(c, pred::IUGE, e2, k232_exp);
                let num_tiny_exp = self.s.m.cmp(c, pred::IULE, e1, k23_exp);
                let num_huge = self.s.m.cmp(c, pred::IUGE, e1, k232_exp);
                let num_gap = self.s.m.cmp(c, pred::SGE, diff, k96);
                let not_den_huge = {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(c, Bin::Xor, den_huge, t)
                };
                let num_gap = self.s.m.bin(c, Bin::And, num_gap, not_den_huge);
                let num_tiny = self.s.m.bin(c, Bin::Or, num_tiny_exp, num_gap);
                let up_raw = self.s.m.select(c, is_den, den_tiny, num_tiny);
                let dn_raw = self.s.m.select(c, is_den, den_huge, num_huge);
                let not_special = {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(c, Bin::Xor, special, t)
                };
                let up = self.s.m.bin(c, Bin::And, up_raw, not_special);
                let dn = self.s.m.bin(c, Bin::And, dn_raw, not_special);
                let uncancelled = {
                    let x_tiny = self.s.m.bin(c, Bin::Xor, den_tiny, num_tiny);
                    let x_huge = self.s.m.bin(c, Bin::Xor, den_huge, num_huge);
                    self.s.m.bin(c, Bin::Or, x_tiny, x_huge)
                };
                let flag_raw = self.s.m.select(c, is_den, uncancelled, up_raw);
                let flag = self.s.m.bin(c, Bin::And, flag_raw, not_special);
                let k_up = self.s.m.f32(0x5F80_0000);
                let k_dn = self.s.m.f32(0x1F80_0000);
                let a_up = self.s.m.bin(c, Bin::Mul, a, k_up);
                let a_dn = self.s.m.bin(c, Bin::Mul, a, k_dn);
                let r = self.s.m.select(c, dn, a_dn, a);
                let r = self.s.m.select(c, up, a_up, r);
                let qnan = self.s.m.f32(0x7FC0_0000);
                let r = self.s.m.select(c, any_zero, qnan, r);
                float(self, r)?;
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, flag);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_div_fmas_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let lo = inst
                    .read(Reg::S(crate::ir::VCC))
                    .ok_or("v_div_fmas_f32 without VCC")?;
                let m = if self.x.native.wave64 {
                    inst.read(Reg::S(crate::ir::VCC + 1))
                        .and_then(|hi| self.x.st.mask_bits(lo, Some(hi)))
                } else {
                    self.x.st.mask_bits(lo, None)
                }
                .ok_or("v_div_fmas_f32 without VCC")?;
                let vcc = self.boolean(m, c)?;
                let tmp = self.fmad(a, bb, cc);
                let ci = self.as_int(cc);
                let (k23, k255, k128) = (self.s.m.i32(23), self.s.m.i32(0xFF), self.s.m.i32(128));
                let sh = self.s.m.bin(c, Bin::LShr, ci, k23);
                let exp = self.s.m.bin(c, Bin::And, sh, k255);
                let exp_ge = self.s.m.cmp(c, pred::IUGE, exp, k128);
                let (k_up, k_dn) = (self.s.m.f32(0x5F80_0000), self.s.m.f32(0x1F80_0000));
                let scale = self.s.m.select(c, exp_ge, k_up, k_dn);
                let scaled = self.s.m.bin(c, Bin::Mul, tmp, scale);
                let r = self.s.m.select(c, vcc, scaled, tmp);
                float(self, r)
            }
            "v_div_fixup_f32" => {
                let (q, den, num) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (qi, di, ni) = (self.as_int(q), self.as_int(den), self.as_int(num));
                let (ksign, kabs, kinf) = (
                    self.s.m.i32(0x8000_0000),
                    self.s.m.i32(0x7FFF_FFFF),
                    self.s.m.i32(0x7F80_0000),
                );
                let (kqnan_bit, kneg_qnan, zero) = (
                    self.s.m.i32(0x0040_0000),
                    self.s.m.i32(0xFFC0_0000),
                    self.s.m.i32(0),
                );
                let sign = {
                    let x = self.s.m.bin(c, Bin::Xor, ni, di);
                    self.s.m.bin(c, Bin::And, x, ksign)
                };
                let q_abs = self.s.m.bin(c, Bin::And, qi, kabs);
                let d_abs = self.s.m.bin(c, Bin::And, di, kabs);
                let n_abs = self.s.m.bin(c, Bin::And, ni, kabs);
                let q_nan = self.s.m.cmp(c, pred::IUGT, q_abs, kinf);
                let d_nan = self.s.m.cmp(c, pred::IUGT, d_abs, kinf);
                let n_nan = self.s.m.cmp(c, pred::IUGT, n_abs, kinf);
                let d_inf = self.s.m.cmp(c, pred::EQ, d_abs, kinf);
                let n_inf = self.s.m.cmp(c, pred::EQ, n_abs, kinf);
                let d_zero = self.s.m.cmp(c, pred::EQ, d_abs, zero);
                let n_zero = self.s.m.cmp(c, pred::EQ, n_abs, zero);
                let both_inf = self.s.m.bin(c, Bin::And, n_inf, d_inf);
                let both_zero = self.s.m.bin(c, Bin::And, n_zero, d_zero);
                let invalid = self.s.m.bin(c, Bin::Or, both_inf, both_zero);
                let make_inf = self.s.m.bin(c, Bin::Or, n_inf, d_zero);
                let make_zero = self.s.m.bin(c, Bin::Or, d_inf, n_zero);
                let signed_q = self.s.m.bin(c, Bin::Or, sign, q_abs);
                let signed_inf = self.s.m.bin(c, Bin::Or, sign, kinf);
                let n_qnan = self.s.m.bin(c, Bin::Or, ni, kqnan_bit);
                let d_qnan = self.s.m.bin(c, Bin::Or, di, kqnan_bit);
                // Priority (highest to lowest): n_nan, d_nan, invalid (0/0 or
                // Inf/Inf), make_inf (n_inf or d_zero), make_zero (d_inf or
                // n_zero), q_nan (overflowed quotient -> signed Inf), signed_q.
                // `q_nan` must stay below `make_zero` because `v_div_scale_f32`
                // and `v_fma_f32(-Inf, 0, 1)` produce qNaN on `0 / x` and `x / Inf`.
                let r = self.s.m.select(c, q_nan, signed_inf, signed_q);
                let r = self.s.m.select(c, make_zero, sign, r);
                let r = self.s.m.select(c, make_inf, signed_inf, r);
                let r = self.s.m.select(c, invalid, kneg_qnan, r);
                let r = self.s.m.select(c, d_nan, d_qnan, r);
                let r = self.s.m.select(c, n_nan, n_qnan, r);
                let rf = self.as_float(r);
                float(self, rf)
            }
            "v_fmac_f32" | "v_mac_f32" | "v_mac_legacy_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let acc = inst.read(Reg::V(reg)).ok_or("an accumulator")?;
                let mut acc = match self.floats.get(&acc) {
                    Some(&x) => x,
                    None => {
                        let x = self.i32_of(acc)?;
                        self.as_float(x)
                    }
                };
                if v.abs >> 2 & 1 != 0 {
                    acc = self.unary(6, acc);
                }
                if v.neg >> 2 & 1 != 0 {
                    let z = self.s.m.f32(0x8000_0000);
                    acc = self.s.m.bin(c, Bin::Sub, z, acc);
                }
                let r = match name {
                    "v_fmac_f32" => self.fmad(a, bb, acc),
                    "v_mac_f32" => {
                        let m = self.s.m.bin(c, Bin::Mul, a, bb);
                        self.s.m.bin(c, Bin::Add, m, acc)
                    }
                    _ => self.legacy_fmad(a, bb, acc),
                };
                float(self, r)
            }
            "v_mad_f32" | "v_madak_f32" | "v_madmk_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let m = self.s.m.bin(c, Bin::Mul, a, bb);
                let r = self.s.m.bin(c, Bin::Add, m, cc);
                float(self, r)
            }
            "v_mad_legacy_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let r = self.legacy_fmad(a, bb, cc);
                float(self, r)
            }
            "v_max3_f32" | "v_min3_f32" | "v_med3_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let r = match name {
                    "v_max3_f32" => {
                        let t = self.max_min(true, a, bb);
                        self.max_min(true, t, cc)
                    }
                    "v_min3_f32" => {
                        let t = self.max_min(false, a, bb);
                        self.max_min(false, t, cc)
                    }
                    _ => self.med3(a, bb, cc),
                };
                float(self, r)
            }
            "v_rcp_f32" | "v_rcp_iflag_f32" => {
                // shortcut: the hardware reciprocal is approximate (1 ULP); this divides.
                let a = f(self, 0)?;
                let one = self.s.m.f32(1.0f32.to_bits());
                let r = self.s.m.bin(c, Bin::SDiv, one, a);
                float(self, r)
            }
            "v_rsq_f32" | "v_sqrt_f32" | "v_log_f32" | "v_exp_f32" | "v_fract_f32"
            | "v_trunc_f32" | "v_floor_f32" | "v_ceil_f32" | "v_rndne_f32" | "v_sin_f32"
            | "v_cos_f32" => {
                let a = f(self, 0)?;
                let op = match name {
                    "v_rsq_f32" => 25,
                    "v_sqrt_f32" => 24,
                    "v_log_f32" => 23,
                    "v_exp_f32" => 21,
                    "v_fract_f32" => 22,
                    "v_trunc_f32" => 29,
                    "v_floor_f32" => 27,
                    "v_ceil_f32" => 28,
                    "v_rndne_f32" => 26,
                    "v_sin_f32" => 13,
                    _ => 12,
                };
                let r = match op {
                    12 | 13 => self.trig_turns(a, op == 12),
                    22 => self.fract(a, 1.0, f32::from_bits(0x3F7F_FFFF)),
                    _ => self.unary(op, a),
                };
                float(self, r)
            }
            "v_cvt_i32_f32" | "v_cvt_u32_f32" => {
                let a = f(self, 0)?;
                // The truncating RDNA2 conversions share D3D's NaN-to-zero rule.
                let op = if name == "v_cvt_u32_f32" {
                    Cast::FpToUi
                } else {
                    Cast::FpToSi
                };
                let r = self.s.m.cast(c, op, a, self.s.t.i32);
                int(self, r)
            }
            "v_cvt_flr_i32_f32" | "v_cvt_rpi_i32_f32" => {
                let a = self.fsrc_unmodified(inst, 0)?;
                let mut bits = self.as_int(a);
                let sign = self.s.m.i32(0x8000_0000);
                let magnitude_mask = self.s.m.i32(0x7fff_ffff);
                // Apply the source modifiers to its bits so NaN saturation sees the modified sign.
                if v.abs & 1 != 0 {
                    bits = self.s.m.bin(c, Bin::And, bits, magnitude_mask);
                }
                if v.neg & 1 != 0 {
                    bits = self.s.m.bin(c, Bin::Xor, bits, sign);
                }
                let a = self.as_float(bits);
                let floor = self.unary(27, a);
                let rounded = if name == "v_cvt_rpi_i32_f32" {
                    // Compare the fraction to the halfway point before rounding.
                    let fraction = self.s.m.bin(c, Bin::Sub, a, floor);
                    let half = self.s.m.f32(0.5f32.to_bits());
                    let up = self.s.m.cmp(c, pred::OGE, fraction, half);
                    let one = self.s.m.f32(1.0f32.to_bits());
                    let next = self.s.m.bin(c, Bin::Add, floor, one);
                    self.s.m.select(c, up, next, floor)
                } else {
                    floor
                };
                let converted = self.s.m.cast(c, Cast::FpToSi, rounded, self.s.t.i32);
                // gfx1036 measurements in Marvisak/VIctory#605 give signed saturation for NaN.
                let magnitude = self.s.m.bin(c, Bin::And, bits, magnitude_mask);
                let infinity = self.s.m.i32(f32::INFINITY.to_bits());
                let nan = self.s.m.cmp(c, pred::IUGT, magnitude, infinity);
                let zero = self.s.m.i32(0);
                let negative = self.s.m.cmp(c, pred::SLT, bits, zero);
                let saturated = self.s.m.select(c, negative, sign, magnitude_mask);
                let r = self.s.m.select(c, nan, saturated, converted);
                int(self, r)
            }
            "v_cvt_f32_f64" => {
                let (lo, hi) = self.f64_pair(inst, 0)?;
                let bits = self.f64_to_f32_bits(lo, hi);
                let r = self.as_float(bits);
                float(self, r)
            }
            "v_cvt_f32_i32" | "v_cvt_f32_u32" | "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1"
            | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => {
                let mut a = s(self, 0)?;
                if let Some(n) = name.strip_prefix("v_cvt_f32_ubyte") {
                    let sh = self.s.m.i32(8 * u32::from(n.as_bytes()[0] - b'0'));
                    let ff = self.s.m.i32(0xff);
                    a = self.s.m.bin(c, Bin::LShr, a, sh);
                    a = self.s.m.bin(c, Bin::And, a, ff);
                }
                let op = if name == "v_cvt_f32_i32" {
                    Cast::SiToFp
                } else {
                    Cast::UiToFp
                };
                let r = self.s.m.cast(c, op, a, self.s.t.f32);
                float(self, r)
            }
            "v_cvt_off_f32_i4" => {
                // The low nibble as a signed 4-bit integer, over 16.
                let a = s(self, 0)?;
                let k28 = self.s.m.i32(28);
                let a = self.s.m.bin(c, Bin::Shl, a, k28);
                let a = self.s.m.bin(c, Bin::AShr, a, k28);
                let f = self.s.m.cast(c, Cast::SiToFp, a, self.s.t.f32);
                let k = self.s.m.f32(0.0625f32.to_bits());
                let r = self.s.m.bin(c, Bin::Mul, f, k);
                float(self, r)
            }
            "v_fma_mix_f32" | "v_fma_mixlo_f16" | "v_fma_mixhi_f16" => {
                // Each source is f32, or with op_sel_hi the low (op_sel: high)
                // f16 half; neg_hi is the absolute value here.
                let mut xs = Vec::new();
                for i in 0..3 {
                    let op = v.src.get(i).ok_or("a missing operand")?;
                    let mut x = if v.opsel_hi >> i & 1 != 0 {
                        let x = self.f16_operand(inst, op)?;
                        let h = if v.opsel >> i & 1 != 0 {
                            let k16 = self.s.m.i32(16);
                            self.s.m.bin(c, Bin::LShr, x, k16)
                        } else {
                            x
                        };
                        self.s
                            .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[h])
                    } else {
                        let x = self.operand(inst, op)?;
                        self.as_float(x)
                    };
                    if v.neg_hi >> i & 1 != 0 {
                        x = self.unary(6, x);
                    }
                    if v.neg >> i & 1 != 0 {
                        let z = self.s.m.f32(0x8000_0000);
                        x = self.s.m.bin(c, Bin::Sub, z, x);
                    }
                    xs.push(x);
                }
                let mut r = self.fmad(xs[0], xs[1], xs[2]);
                if name == "v_fma_mix_f32" {
                    return float(self, r);
                }
                if v.clamp {
                    r = self.unary(7, r);
                }
                // The f16 result goes to one half; the other half stays.
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a mixed-precision result");
                };
                let old = match inst.read(Reg::V(reg)) {
                    Some(o) => self.i32_of(o)?,
                    None => self.s.m.i32(0),
                };
                let h = self
                    .s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, self.s.t.i32, 130, &[r]);
                let (keep, h) = if name == "v_fma_mixhi_f16" {
                    let k16 = self.s.m.i32(16);
                    (0xFFFF, self.s.m.bin(c, Bin::Shl, h, k16))
                } else {
                    (0xFFFF_0000, h)
                };
                let keep = self.s.m.i32(keep);
                let old = self.s.m.bin(c, Bin::And, old, keep);
                let x = self.s.m.bin(c, Bin::Or, old, h);
                self.write(inst, Reg::V(reg), x, guard);
                Ok(())
            }
            "v_cvt_pkrtz_f16_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let lo = self.f16_toward_zero(a);
                let hi = self.f16_toward_zero(bb);
                let sh = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, hi, sh);
                let r = self.s.m.bin(c, Bin::Or, lo, hi);
                int(self, r)
            }
            "v_cvt_f16_f32" if v.opsel == 0 => {
                // Rounded to nearest even (the MODE default) into the low half.
                let a = f(self, 0)?;
                let r = self
                    .s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, self.s.t.i32, 130, &[a]);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 16-bit result outside a VGPR");
                };
                let r = self.low_half(inst, reg, r);
                int(self, r)
            }
            "v_pack_b32_f16" => {
                // Two f16 sources (op_sel: their high halves; abs and neg on
                // the sign bit) into the low and high half.
                let mut halves = Vec::new();
                for k in 0..2 {
                    let op = v.src.get(k).ok_or("a missing operand")?;
                    let mut x = self.f16_operand(inst, op)?;
                    if v.opsel >> k & 1 != 0 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(c, Bin::LShr, x, k16);
                    }
                    let mask = if v.abs >> k & 1 != 0 { 0x7FFF } else { 0xFFFF };
                    let mask = self.s.m.i32(mask);
                    x = self.s.m.bin(c, Bin::And, x, mask);
                    if v.neg >> k & 1 != 0 {
                        let sign = self.s.m.i32(0x8000);
                        x = self.s.m.bin(c, Bin::Xor, x, sign);
                    }
                    halves.push(x);
                }
                let k16 = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, halves[1], k16);
                let r = self.s.m.bin(c, Bin::Or, halves[0], hi);
                int(self, r)
            }
            "v_cvt_f32_f16" if v.opsel == 0 => {
                let a = s(self, 0)?;
                let r = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[a]);
                float(self, r)
            }
            "v_cndmask_b32" => {
                let (mask, high) = match v.src.get(2) {
                    Some(&Operand::Scalar { code, .. }) => (
                        inst.read(Reg::S(code)),
                        self.x
                            .native
                            .wave64
                            .then(|| inst.read(Reg::S(code + 1)))
                            .flatten(),
                    ),
                    _ => (None, None),
                };
                const UNTRACKED: Why = "a select on an untracked mask";
                let tracked = mask.and_then(|lo| {
                    if self.x.native.wave64 {
                        high.and_then(|hi| self.x.st.mask_bits(lo, Some(hi)))
                    } else {
                        self.x.st.mask_bits(lo, None)
                    }
                });
                let cond = match tracked {
                    Some(m) => self.boolean(m, c)?,
                    // A mask the code holds as a number (a constant bit
                    // pattern: every other lane, every other pair...):
                    // this lane's bit of it. Exact where host lanes are
                    // the console's.
                    None if self.mask_data == MaskData::Console => {
                        // Each host wave taken as a wave of its own has no
                        // console lane numbers to pick the bits by.
                        if self.local {
                            return Err("a constant lane mask in a half-wave");
                        }
                        let m = mask.ok_or(UNTRACKED)?;
                        let lo = self.i32_of(m).map_err(|_| UNTRACKED)?;
                        // wave64: the register after it holds lanes 32-63.
                        let hi = if self.x.native.wave64 {
                            let h = high.ok_or(UNTRACKED)?;
                            Some(self.i32_of(h).map_err(|_| UNTRACKED)?)
                        } else {
                            None
                        };
                        self.cross_lane(false)?;
                        self.lane_bit(c, lo, hi)
                    }
                    None => return Err(UNTRACKED),
                };
                if v.abs != 0 || v.neg != 0 {
                    let (a, bb) = (f(self, 0)?, f(self, 1)?);
                    let r = self.s.m.select(c, cond, bb, a);
                    return float(self, r);
                }
                let (a, bb) = (s(self, 0)?, s(self, 1)?);
                let r = self.s.m.select(c, cond, bb, a);
                int(self, r)
            }
            "v_add_nc_u32" | "v_sub_nc_u32" | "v_subrev_nc_u32" | "v_add3_u32" | "v_add_co_u32"
            | "v_sub_co_u32" | "v_subrev_co_u32" | "v_add_co_ci_u32" | "v_sub_co_ci_u32"
            | "v_subrev_co_ci_u32"
                if v.clamp || v.carry.is_some() =>
            {
                // The carry (borrow) out is a lane mask: this lane's bit.
                let (mut a, mut bb) = (s(self, 0)?, s(self, 1)?);
                if name.contains("subrev") {
                    std::mem::swap(&mut a, &mut bb);
                }
                let cin = if name.ends_with("_ci_u32") {
                    let (lo, hi) = match v.src.get(2) {
                        Some(&Operand::Scalar { code, .. }) => (
                            inst.read(Reg::S(code)),
                            self.x
                                .native
                                .wave64
                                .then(|| inst.read(Reg::S(code + 1)))
                                .flatten(),
                        ),
                        _ => (None, None),
                    };
                    let m = lo
                        .and_then(|lo| {
                            if self.x.native.wave64 {
                                hi.and_then(|hi| self.x.st.mask_bits(lo, Some(hi)))
                            } else {
                                self.x.st.mask_bits(lo, None)
                            }
                        })
                        .ok_or("a carry-in from an untracked mask")?;
                    Some(self.boolean(m, c)?)
                } else {
                    None
                };
                let add = name.starts_with("v_add");
                let (mut r, mut carry) = self.add_sub_carry(c, add, a, bb, cin);
                if name == "v_add3_u32" {
                    let third = s(self, 2)?;
                    let (sum, third_carry) = self.add_sub_carry(c, true, r, third, None);
                    r = sum;
                    carry = self.s.m.bin(c, Bin::Or, carry, third_carry);
                }
                if v.clamp && v.omod == 0 {
                    // Only the vector result saturates. SDST keeps this lane's carry or borrow.
                    let Some(Operand::Vector { reg, .. }) = v.dst else {
                        return Err("a result without a vector register");
                    };
                    let limit = self.s.m.i32(if add { u32::MAX } else { 0 });
                    let saturated = self.s.m.select(c, carry, limit, r);
                    self.write(inst, Reg::V(reg), saturated, guard);
                } else {
                    int(self, r)?;
                }
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, carry);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_permlane16_b32" | "v_permlanex16_b32" => {
                // RDNA2 ISA 12.12: each nibble of {src2, src1} selects a lane
                // in this row of 16, or the other row of the same 32-lane half.
                // OP_SEL[0:1] are fetch-inactive and bound-control, not half selects.
                if v.abs != 0 || v.neg != 0 || v.opsel & !3 != 0 {
                    return Err("permlane input modifiers");
                }
                self.cross_lane(false)?;
                let fetch_inactive = v.opsel & 1 != 0;
                if fetch_inactive && !self.all_lane_block(self.cur_ir) {
                    // DXIL cannot read the last VGPR value of a host invocation
                    // that has left through a lane branch. A guard keeps it here.
                    return Err("a permlane fetch from lanes outside the host branch");
                }
                let (x, lo, hi) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let lane = self.lane_index();
                let (k7, k8, k15, k16, k4, zero) = (
                    self.s.m.i32(7),
                    self.s.m.i32(8),
                    self.s.m.i32(15),
                    self.s.m.i32(16),
                    self.s.m.i32(4),
                    self.s.m.i32(0),
                );
                let pos = self.s.m.bin(c, Bin::And, lane, k15);
                let lower = self.s.m.cmp(c, pred::IULT, pos, k8);
                let packed = self.s.m.select(c, lower, lo, hi);
                let shift = self.s.m.bin(c, Bin::And, pos, k7);
                let shift = self.s.m.bin(c, Bin::Mul, shift, k4);
                let pick = self.s.m.bin(c, Bin::LShr, packed, shift);
                let pick = self.s.m.bin(c, Bin::And, pick, k15);
                let not15 = self.s.m.i32(!15);
                let mut row = self.s.m.bin(c, Bin::And, lane, not15);
                if name == "v_permlanex16_b32" {
                    row = self.s.m.bin(c, Bin::Xor, row, k16);
                }
                let src = self.s.m.bin(c, Bin::Or, row, pick);
                let r = if fetch_inactive {
                    self.read_lane(x, src)
                } else {
                    // Ballot the console EXEC guard as well as the host's active
                    // invocations. Never shuffle from an inactive host lane.
                    let enabled = self
                        .active_guard(guard)
                        .unwrap_or_else(|| self.s.m.bool(true));
                    let active = self.lane_active(enabled, src);
                    let safe = self.s.m.select(c, active, src, lane);
                    let read = self.read_lane(x, safe);
                    let fallback = if v.opsel & 2 != 0 {
                        zero
                    } else {
                        let Some(Operand::Vector { reg, .. }) = v.dst else {
                            return Err("a permlane result outside a VGPR");
                        };
                        self.i32_of(inst.read(Reg::V(reg)).ok_or("a permlane old value")?)?
                    };
                    self.s.m.select(c, active, read, fallback)
                };
                int(self, r)
            }
            "v_readlane_b32" => {
                let (a, lane) = (s(self, 0)?, s(self, 1)?);
                // A computed lane in a pixel or vertex program is a host lane
                // (from a mask or `v_mbcnt`); a constant one is the console's.
                if self.mask_data == MaskData::Host && !matches!(lane, V::Const(_)) {
                    self.s.flags |= flags::WAVE_OPS;
                } else {
                    self.cross_lane(false)?;
                }
                if let Some(slot) = self.exchange.as_ref().map(|e| e.0) {
                    if self.local && self.local_any {
                        // this host wave's lane of that number (lanes 32..63 are 0..31 here)
                        let k31 = self.s.m.i32(31);
                        let here = self.s.m.bin(self.cur, Bin::And, lane, k31);
                        let r = self.read_lane(a, here);
                        return int(self, r);
                    }
                    if self.local {
                        return Err("a lane read in a half-wave");
                    }
                    if self.exchange.as_ref().is_some_and(|e| e.1) {
                        // a group of 32 or fewer: the lane is in this host wave
                        let mask = self.s.m.i32(self.wave() - 1);
                        let lane = self.s.m.bin(self.cur, Bin::And, lane, mask);
                        let r = self.read_lane(a, lane);
                        return int(self, r);
                    }
                    // the lane that holds it may be in the other host wave: it gives it through LDS
                    if !self.all_lanes(self.cur_ir) {
                        need(self.cur_ir);
                        return Err("a lane read where not every lane runs");
                    }
                    let k63 = self.s.m.i32(63);
                    let lane = self.s.m.bin(self.cur, Bin::And, lane, k63);
                    let cl = self.console_lane();
                    let is = self.s.m.cmp(self.cur, pred::EQ, cl, lane);
                    let k = self.exchange_pair(slot);
                    let at = self.begin_guarded(Some(is));
                    let lds = self.s.lds();
                    let ptr = self.s.m.element(self.cur, lds, k);
                    self.s.m.store(self.cur, ptr, a);
                    self.end_guarded(at, &[]);
                    let c2 = self.cur;
                    self.group_sync(c2);
                    let ptr = self.s.m.element(c2, lds, k);
                    let r = self.s.m.load(c2, ptr);
                    self.group_sync(c2);
                    return int(self, r);
                }
                let lane = if self.mask_data == MaskData::Host {
                    lane
                } else {
                    let mask = self.s.m.i32(self.wave() - 1);
                    self.s.m.bin(self.cur, Bin::And, lane, mask)
                };
                let r = self.read_lane(a, lane);
                int(self, r)
            }
            "v_writelane_b32" => {
                // The lane given takes the scalar; the others keep their value.
                // On RDNA 2, v_writelane_b32 ignores EXEC and masks the lane index
                // to the wave size (low 5 bits in wave32, low 6 bits in wave64).
                let (a, lane) = (s(self, 0)?, s(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a lane write");
                };
                let old = match inst.read(Reg::V(reg)) {
                    Some(o) => self.i32_of(o)?,
                    None => self.s.m.i32(0),
                };
                self.cross_lane(false)?;
                if self.local && !self.local_any {
                    return Err("a lane write in a half-wave");
                }
                let me = self.console_lane();
                let mask = self.s.m.i32(if self.x.native.wave64 { 63 } else { 31 });
                let lane = self.s.m.bin(c, Bin::And, lane, mask);
                let is = self.s.m.cmp(c, pred::EQ, me, lane);
                let r = self.s.m.select(c, is, a, old);
                self.write_i(inst, r, None)
            }
            "v_readfirstlane_b32"
                if inst
                    .writes
                    .first()
                    .is_some_and(|w| self.x.res.waterfall.reads.contains(&w.1)) =>
            {
                // A waterfall loop's read of a descriptor dword: the lane's own.
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_readfirstlane_b32"
                if matches!(v.src.first(), Some(&Operand::Vector { reg, .. })
                    if inst.read(Reg::V(reg)).is_some_and(|x| self.own_bits.alike.contains(&x))) =>
            {
                // The bits a loop over a wave OR has still to visit (`own_bits`): every lane of
                // the host wave holds the same, so the first lane's is the lane's own.
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_readfirstlane_b32" => {
                let a = s(self, 0)?;
                let (mine, any) = self.first_lane(a, guard);
                // two host waves that exchange: the console's first lane may be in the other
                // one, unless every lane holds the same value
                let alike = match v.src.first() {
                    Some(&Operand::Vector { reg, .. }) => inst
                        .read(Reg::V(reg))
                        .is_some_and(|x| self.uniform.contains(&x)),
                    _ => true,
                };
                let halves = self.exchange.as_ref().is_some_and(|e| !e.1) && !self.local;
                let r = if halves && !alike {
                    if !self.all_lanes(self.cur_ir) {
                        // shortcut: taking the host wave's own first lane would be
                        // exact when the value is the same in every lane of
                        // the console wave (the ray-tracing builder's scans read a sum of
                        // scalars this way, inside a loop whose exit is per console wave).
                        need(self.cur_ir);
                        return Err("a first-lane read where not every lane runs");
                    }
                    let c = self.cur;
                    if self.active_guard(guard).is_none()
                        && super::shader_opt() & super::bitcode::opt::FIRST != 0
                    {
                        // Every lane is in EXEC: the console's first lane is
                        // lane 0, which the lower half of every console wave
                        // has. No half needs to ask the other whether it has
                        // a lane (an exchange of the constant 1: two group
                        // barriers), and the lower half's value is the answer.
                        let (lo, _) = self.exchange_halves(c, mine);
                        lo
                    } else {
                        let i32t = self.s.t.i32;
                        let has = self.s.m.cast(c, Cast::ZExt, any, i32t);
                        let (lo_has, hi_has) = self.exchange_halves(c, has);
                        let (lo, hi) = self.exchange_halves(c, mine);
                        let z = self.s.m.i32(0);
                        let in_lo = self.s.m.cmp(c, pred::NE, lo_has, z);
                        let in_hi = self.s.m.cmp(c, pred::NE, hi_has, z);
                        // neither half has a lane in EXEC: the console reads lane 0
                        let hi = self.s.m.select(c, in_hi, hi, lo);
                        self.s.m.select(c, in_lo, lo, hi)
                    }
                } else {
                    mine
                };
                int(self, r)
            }
            _ => {
                let r = self.integer(inst, name)?;
                int(self, r)
            }
        }
    }

    /// A 64-bit source (a register pair; inline constants sign-extend).
    fn src64(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.abs >> k & 1 != 0 || v.neg >> k & 1 != 0 || v.sdwa.is_some() || v.dpp.is_some() {
            return Err("64-bit operand modifiers");
        }
        let c = self.cur;
        let i64t = self.s.m.int(64);
        self.s.flags |= flags::INT64;
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let pair = |l: &mut Self, r: Reg, r1: Reg| -> Result<V, Why> {
            let lo = l.i32_of(inst.read(r).ok_or("an unread operand")?)?;
            let hi = l.i32_of(inst.read(r1).ok_or("an unread operand")?)?;
            Ok(l.join64(lo, hi))
        };
        match op {
            Operand::Vector { reg, .. } => pair(self, Reg::V(reg), Reg::V(reg + 1)),
            Operand::Scalar { code, .. } if code != NULL => {
                pair(self, Reg::S(code), Reg::S(code + 1))
            }
            Operand::Const(k @ 128..=208) => {
                let x = crate::resource::inline(k).ok_or("a special operand")?;
                Ok(self.s.m.int_const(i64t, i64::from(x as i32)))
            }
            // A signed 64-bit operand sign-extends its 32-bit literal, as
            // the hardware does (LLVM's AMDGPU operand rules).
            Operand::Literal(x) if inst.name().ends_with("_i64") => {
                Ok(self.s.m.int_const(i64t, i64::from(x as i32)))
            }
            _ => {
                // Literals (of unsigned and bit operands) and the null
                // register: zero-extended.
                let x = self.operand(inst, &op)?;
                Ok(self.s.m.cast(c, Cast::ZExt, x, i64t))
            }
        }
    }

    /// Reads an IEEE-754 binary64 operand as `(lo, hi)` 32-bit words, applying
    /// `abs` and `neg` input modifiers on operand `k`.
    fn f64_pair(&mut self, inst: &Inst, k: usize) -> Result<(V, V), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.sdwa.is_some() || v.dpp.is_some() {
            return Err("64-bit operand modifiers");
        }
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let pair = |l: &mut Self, r: Reg, r1: Reg| -> Result<(V, V), Why> {
            let lo = l.i32_of(inst.read(r).ok_or("an unread operand")?)?;
            let hi = l.i32_of(inst.read(r1).ok_or("an unread operand")?)?;
            Ok((lo, hi))
        };
        let (lo, mut hi) = match op {
            Operand::Vector { reg, .. } => pair(self, Reg::V(reg), Reg::V(reg + 1))?,
            Operand::Scalar { code, .. } if code != NULL => {
                pair(self, Reg::S(code), Reg::S(code + 1))?
            }
            Operand::Const(code @ 128..=208) => {
                let lo = crate::resource::inline(code).ok_or("an inline integer operand")?;
                let hi = (lo as i32 >> 31) as u32;
                (self.s.m.i32(lo), self.s.m.i32(hi))
            }
            Operand::Const(c @ 240..=248) => {
                const INLINE_F64: [f64; 9] = [
                    0.5,
                    -0.5,
                    1.0,
                    -1.0,
                    2.0,
                    -2.0,
                    4.0,
                    -4.0,
                    1.0 / std::f64::consts::TAU,
                ];
                let bits = INLINE_F64[(c - 240) as usize].to_bits();
                (self.s.m.i32(bits as u32), self.s.m.i32((bits >> 32) as u32))
            }
            // GFX10 places a 32-bit literal in the high 32 bits of a 64-bit float operand.
            Operand::Literal(x) => (self.s.m.i32(0), self.s.m.i32(x)),
            _ => return Err("a 64-bit float operand"),
        };
        let c = self.cur;
        if v.abs >> k & 1 != 0 {
            let mask = self.s.m.i32(0x7FFF_FFFF);
            hi = self.s.m.bin(c, Bin::And, hi, mask);
        }
        if v.neg >> k & 1 != 0 {
            let sign = self.s.m.i32(0x8000_0000);
            hi = self.s.m.bin(c, Bin::Xor, hi, sign);
        }
        Ok((lo, hi))
    }

    /// Converts IEEE-754 binary64 `(lo, hi)` to binary32 bits with round-to-nearest-even,
    /// without requiring host `DOUBLES` (`f64`) support.
    fn f64_to_f32_bits(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let k0 = self.s.m.i32(0);
        let k1 = self.s.m.i32(1);
        let sign_mask = self.s.m.i32(0x8000_0000);
        let sign = self.s.m.bin(c, Bin::And, hi, sign_mask);

        let k20 = self.s.m.i32(20);
        let k7ff = self.s.m.i32(0x7FF);
        let exp64 = self.s.m.bin(c, Bin::LShr, hi, k20);
        let exp64 = self.s.m.bin(c, Bin::And, exp64, k7ff);

        let frac_mask = self.s.m.i32(0x000F_FFFF);
        let frac_hi = self.s.m.bin(c, Bin::And, hi, frac_mask);
        let frac_any = self.s.m.bin(c, Bin::Or, frac_hi, lo);
        let frac_nz = self.s.m.cmp(c, pred::NE, frac_any, k0);

        let k3 = self.s.m.i32(3);
        let k29 = self.s.m.i32(29);
        let m23_hi = self.s.m.bin(c, Bin::Shl, frac_hi, k3);
        let m23_lo = self.s.m.bin(c, Bin::LShr, lo, k29);
        let m23 = self.s.m.bin(c, Bin::Or, m23_hi, m23_lo);

        let rem_mask = self.s.m.i32(0x1FFF_FFFF);
        let rem = self.s.m.bin(c, Bin::And, lo, rem_mask);
        let half_rem = self.s.m.i32(0x1000_0000);
        let gt_half = self.s.m.cmp(c, pred::IUGT, rem, half_rem);
        let eq_half = self.s.m.cmp(c, pred::EQ, rem, half_rem);
        let m23_odd_bit = self.s.m.bin(c, Bin::And, m23, k1);
        let m23_odd = self.s.m.cmp(c, pred::NE, m23_odd_bit, k0);
        let tie_up = self.s.m.bin(c, Bin::And, eq_half, m23_odd);
        let norm_round = self.s.m.bin(c, Bin::Or, gt_half, tie_up);
        let norm_inc = self.s.m.select(c, norm_round, k1, k0);

        // Normal range: exp64 in [897, 1150] -> exp32 in [1, 254].
        let k896 = self.s.m.i32(896);
        let k23 = self.s.m.i32(23);
        let exp32 = self.s.m.bin(c, Bin::Sub, exp64, k896);
        let exp32_sh = self.s.m.bin(c, Bin::Shl, exp32, k23);
        let norm_body = self.s.m.bin(c, Bin::Add, exp32_sh, m23);
        let norm_body = self.s.m.bin(c, Bin::Add, norm_body, norm_inc);
        let norm_res = self.s.m.bin(c, Bin::Or, sign, norm_body);

        // Subnormal range: exp64 in [874, 896] -> shift in [1, 23].
        let k897 = self.s.m.i32(897);
        let k32 = self.s.m.i32(32);
        let k31 = self.s.m.i32(31);
        let imp = self.s.m.i32(0x0080_0000);
        let sig24 = self.s.m.bin(c, Bin::Or, imp, m23);
        let raw_shift = self.s.m.bin(c, Bin::Sub, k897, exp64);
        // Clamp shift to [1, 23] so shifts never produce poison outside the subnormal branch.
        let lt1 = self.s.m.cmp(c, pred::IULT, raw_shift, k1);
        let shift = self.s.m.select(c, lt1, k1, raw_shift);
        let gt23 = self.s.m.cmp(c, pred::IUGT, shift, k23);
        let shift = self.s.m.select(c, gt23, k23, shift);
        let sub_m = self.s.m.bin(c, Bin::LShr, sig24, shift);
        let inv_shift = self.s.m.bin(c, Bin::Sub, k32, shift);
        let lost = self.s.m.bin(c, Bin::Shl, sig24, inv_shift);
        let round_bit = self.s.m.bin(c, Bin::LShr, lost, k31);
        let round_on = self.s.m.cmp(c, pred::NE, round_bit, k0);
        let low31 = self.s.m.i32(0x7FFF_FFFF);
        let lost_lo = self.s.m.bin(c, Bin::And, lost, low31);
        let sticky = self.s.m.bin(c, Bin::Or, lost_lo, rem);
        let sticky_on = self.s.m.cmp(c, pred::NE, sticky, k0);
        let sub_odd_bit = self.s.m.bin(c, Bin::And, sub_m, k1);
        let sub_odd = self.s.m.cmp(c, pred::NE, sub_odd_bit, k0);
        let sub_tie = self.s.m.bin(c, Bin::Or, sticky_on, sub_odd);
        let sub_round = self.s.m.bin(c, Bin::And, round_on, sub_tie);
        let sub_inc = self.s.m.select(c, sub_round, k1, k0);
        let sub_body = self.s.m.bin(c, Bin::Add, sub_m, sub_inc);
        let sub_res = self.s.m.bin(c, Bin::Or, sign, sub_body);

        // Underflow range: exp64 < 874. Only exp64 == 873 with non-zero fraction rounds up to min subnormal (1).
        let k873 = self.s.m.i32(873);
        let eq873 = self.s.m.cmp(c, pred::EQ, exp64, k873);
        let round_min = self.s.m.bin(c, Bin::And, eq873, frac_nz);
        let min_bit = self.s.m.select(c, round_min, k1, k0);
        let under_res = self.s.m.bin(c, Bin::Or, sign, min_bit);

        // Overflow / Inf / NaN: exp64 >= 1151.
        let is_exp_all = self.s.m.cmp(c, pred::EQ, exp64, k7ff);
        let is_nan = self.s.m.bin(c, Bin::And, is_exp_all, frac_nz);
        let inf_bits = self.s.m.i32(0x7F80_0000);
        let qnan_bits = self.s.m.i32(0x7FC0_0000);
        let nan_body = self.s.m.bin(c, Bin::Or, qnan_bits, m23);
        let over_body = self.s.m.select(c, is_nan, nan_body, inf_bits);
        let over_res = self.s.m.bin(c, Bin::Or, sign, over_body);

        // Select final result by exponent range.
        let k874 = self.s.m.i32(874);
        let k1151 = self.s.m.i32(1151);
        let is_under = self.s.m.cmp(c, pred::IULT, exp64, k874);
        let is_sub = self.s.m.cmp(c, pred::IULT, exp64, k897);
        let is_over = self.s.m.cmp(c, pred::IUGE, exp64, k1151);
        let r = self.s.m.select(c, is_over, over_res, norm_res);
        let r = self.s.m.select(c, is_sub, sub_res, r);
        self.s.m.select(c, is_under, under_res, r)
    }

    fn join64(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let ty = self.s.m.int(64);
        let lo = self.s.m.cast(c, Cast::ZExt, lo, ty);
        let hi = self.s.m.cast(c, Cast::ZExt, hi, ty);
        let shift = self.s.m.int_const(ty, 32);
        let hi = self.s.m.bin(c, Bin::Shl, hi, shift);
        self.s.m.bin(c, Bin::Or, lo, hi)
    }

    /// The bits of the float nearest the double whose dwords are `lo` and
    /// `hi`, on 32-bit integers: round to nearest even, infinities and NaN
    /// kept (a NaN stays quiet), a result below the smallest normal float
    /// signed zero (flushed, as the console's default float mode does).
    // The flush-to-zero form of v_cvt_f32_f64: kept beside the IEEE form in use until the console's
    // float mode for this instruction is checked.
    #[allow(dead_code)]
    fn f64_bits_to_f32_bits(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let (k20, k29, k3, k23) = (k(self, 20), k(self, 29), k(self, 3), k(self, 23));
        let sign_mask = k(self, 0x8000_0000);
        let sign = self.s.m.bin(c, Bin::And, hi, sign_mask);
        let e = self.s.m.bin(c, Bin::LShr, hi, k20);
        let e_mask = k(self, 0x7ff);
        let e = self.s.m.bin(c, Bin::And, e, e_mask);
        // The top 23 bits of the 52-bit mantissa, and the 29 below them.
        let m_mask = k(self, 0x000f_ffff);
        let mh = self.s.m.bin(c, Bin::And, hi, m_mask);
        let mh = self.s.m.bin(c, Bin::Shl, mh, k3);
        let ml = self.s.m.bin(c, Bin::LShr, lo, k29);
        let m = self.s.m.bin(c, Bin::Or, mh, ml);
        let rest_mask = k(self, 0x1fff_ffff);
        let rest = self.s.m.bin(c, Bin::And, lo, rest_mask);
        // Round to nearest even: up past half, or at half when odd.
        let half = k(self, 0x1000_0000);
        let one = k(self, 1);
        let above = self.s.m.cmp(c, pred::IUGT, rest, half);
        let at = self.s.m.cmp(c, pred::EQ, rest, half);
        let odd = self.s.m.bin(c, Bin::And, m, one);
        let zero = k(self, 0);
        let odd = self.s.m.cmp(c, pred::NE, odd, zero);
        let tie = self.s.m.bin(c, Bin::And, at, odd);
        let up = self.s.m.bin(c, Bin::Or, above, tie);
        let up = self.s.m.select(c, up, one, zero);
        // Rebias the exponent (1023 → 127); a carry out of the mantissa
        // steps the exponent, up to infinity.
        let bias = k(self, 1023 - 127);
        let e32 = self.s.m.bin(c, Bin::Sub, e, bias);
        let ex = self.s.m.bin(c, Bin::Shl, e32, k23);
        let normal = self.s.m.bin(c, Bin::Add, ex, m);
        let normal = self.s.m.bin(c, Bin::Add, normal, up);
        let normal = self.s.m.bin(c, Bin::Or, normal, sign);
        // Exponents out of the float's range (signed, after rebiasing).
        let inf = k(self, 0x7f80_0000);
        let inf = self.s.m.bin(c, Bin::Or, inf, sign);
        let k255 = k(self, 255);
        let big = self.s.m.cmp(c, pred::SGE, e32, k255);
        let small = self.s.m.cmp(c, pred::SLE, e32, zero);
        let r = self.s.m.select(c, big, inf, normal);
        let r = self.s.m.select(c, small, sign, r);
        // Infinity and NaN (a NaN with any mantissa bit set stays a NaN).
        let all = k(self, 0x7ff);
        let special = self.s.m.cmp(c, pred::EQ, e, all);
        let any = self.s.m.bin(c, Bin::Or, mh, ml);
        let any = self.s.m.bin(c, Bin::Or, any, rest);
        let nan = self.s.m.cmp(c, pred::NE, any, zero);
        let quiet = k(self, 0x0040_0000);
        let quiet = self.s.m.select(c, nan, quiet, zero);
        let special_bits = self.s.m.bin(c, Bin::Or, inf, quiet);
        self.s.m.select(c, special, special_bits, r)
    }

    /// The low and high dwords of an i64.
    fn split64(&mut self, x: V) -> (V, V) {
        let c = self.cur;
        let i64t = self.s.m.int(64);
        let k32 = self.s.m.int_const(i64t, 32);
        let lo = self.s.m.cast(c, Cast::Trunc, x, self.s.t.i32);
        let hi = self.s.m.bin(c, Bin::LShr, x, k32);
        let hi = self.s.m.cast(c, Cast::Trunc, hi, self.s.t.i32);
        (lo, hi)
    }

    /// Source `k` of a 16-bit operation in the low 16 bits (the rest 0):
    /// op_sel (or an SDWA word select) picks the high half; inline float
    /// constants are f16 values here.
    fn half_src(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let mut high = v.opsel >> k & 1 != 0;
        if let Some(sd) = v.sdwa {
            match sd.src_sel.get(k).copied().unwrap_or(6) {
                4 => {}
                5 => high = true,
                6 => {}
                _ => return Err("a byte select on a 16-bit operation"),
            }
        }
        let x = match self.src0 {
            Some(x) if k == 0 => x,
            _ => self.f16_operand(inst, &op)?,
        };
        let c = self.cur;
        let x = if high {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// An f16 source as an f32 (exact), with its abs/neg modifiers.
    fn half_fsrc(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let h = self.half_src(inst, k)?;
        let f32t = self.s.t.f32;
        let mut f = self
            .s
            .op(self.cur, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
        if v.abs >> k & 1 != 0 {
            f = self.unary(6, f);
        }
        if v.neg >> k & 1 != 0 {
            let z = self.s.m.f32(0x8000_0000);
            f = self.s.m.bin(self.cur, Bin::Sub, z, f);
        }
        Ok(f)
    }

    /// Writes a 16-bit result (low bits of `x`) into the destination's low
    /// half, or its high half with op_sel bit 3 (or an SDWA WORD_1 select);
    /// the other half is kept (GFX10).
    fn write_half(&mut self, inst: &Inst, x: V, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a 16-bit result outside a VGPR");
        };
        let mut high = v.opsel >> 3 & 1 != 0;
        // SDWA: the word written, the other one kept (preserve) or zero
        // (pad; a sign extension above the high word adds nothing).
        let mut keep = true;
        if let Some(sd) = v.sdwa {
            match (sd.dst_sel, sd.dst_unused) {
                (4, 2) => {}
                (5, 2) => high = true,
                (4 | 6, _) => keep = false,
                (5, _) => (high, keep) = (true, false),
                _ => return Err("an SDWA destination of a 16-bit operation"),
            }
        }
        let c = self.cur;
        let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
            Some(Ok(o)) if keep => o,
            _ => self.s.m.i32(0),
        };
        let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
        let x = self.s.m.bin(c, Bin::And, x, low);
        let r = if high {
            let o = self.s.m.bin(c, Bin::And, old, low);
            let x = self.s.m.bin(c, Bin::Shl, x, k16);
            self.s.m.bin(c, Bin::Or, o, x)
        } else {
            let keep = self.s.m.i32(0xFFFF_0000);
            let o = self.s.m.bin(c, Bin::And, old, keep);
            self.s.m.bin(c, Bin::Or, o, x)
        };
        self.write_placed(inst, Reg::V(reg), r, guard);
        Ok(())
    }

    /// 16-bit operations, computed in f32 or i32: f16 sums, differences and
    /// products are exact there and round once to f16 (f32 has the 2 x 11 +
    /// 2 bits that make double rounding harmless); `None` if `name` is none.
    fn valu16(&mut self, inst: &Inst, name: &str, guard: Option<V>) -> Option<Result<(), Why>> {
        const FLOAT2: &[&str] = &[
            "v_add_f16",
            "v_sub_f16",
            "v_subrev_f16",
            "v_mul_f16",
            "v_max_f16",
            "v_min_f16",
        ];
        const FLOAT3: &[&str] = &[
            "v_fma_f16",
            "v_mad_f16",
            "v_fmac_f16",
            "v_mac_f16",
            "v_max3_f16",
            "v_min3_f16",
            "v_med3_f16",
        ];
        const FLOAT1: &[&str] = &[
            "v_rcp_f16",
            "v_sqrt_f16",
            "v_rsq_f16",
            "v_log_f16",
            "v_exp_f16",
            "v_fract_f16",
            "v_trunc_f16",
            "v_floor_f16",
            "v_ceil_f16",
            "v_rndne_f16",
            "v_sin_f16",
            "v_cos_f16",
            "v_cvt_f16_u16",
            "v_cvt_f16_i16",
        ];
        const INT: &[&str] = &[
            "v_add_nc_u16",
            "v_sub_nc_u16",
            "v_subrev_nc_u16",
            "v_mul_lo_u16",
            "v_lshlrev_b16",
            "v_lshrrev_b16",
            "v_ashrrev_i16",
            "v_max_u16",
            "v_max_i16",
            "v_min_u16",
            "v_min_i16",
            "v_cvt_u16_f16",
            "v_cvt_i16_f16",
            "v_cvt_norm_i16_f16",
            "v_cvt_norm_u16_f16",
        ];
        let all = [FLOAT1, FLOAT2, FLOAT3, INT];
        if !all.iter().any(|l| l.contains(&name))
            && !matches!(name, "v_cvt_f16_f32" | "v_cvt_f32_f16")
        {
            return None;
        }
        Some(self.valu16_op(inst, name, guard, FLOAT1, FLOAT2, FLOAT3))
    }

    #[allow(clippy::too_many_arguments)]
    fn valu16_op(
        &mut self,
        inst: &Inst,
        name: &str,
        guard: Option<V>,
        float1: &[&str],
        float2: &[&str],
        float3: &[&str],
    ) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let c = self.cur;
        let i32t = self.s.t.i32;
        let f32t = self.s.t.f32;
        if name == "v_cvt_f32_f16" {
            let f = self.half_fsrc(inst, 0)?;
            return self.write_f(inst, f, guard);
        }
        let float_result = |l: &mut Self, mut f: V| -> Result<(), Why> {
            match v.omod {
                0 => {}
                k => {
                    let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(k)];
                    let k = l.s.m.f32(factor.to_bits());
                    f = l.s.m.bin(l.cur, Bin::Mul, f, k);
                }
            }
            if v.clamp {
                f = l.unary(7, f);
            }
            // The console rounds to nearest; the host's conversion may round toward zero
            // (NVIDIA's does), one step of the last place lower where the two differ.
            // shortcut: the host's conversion ([`f16_nearest_on`]: the console's
            // costs a dozen instructions per result).
            let h = if f16_nearest_on() {
                l.f16_nearest(f)
            } else {
                l.s.op(l.cur, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
            };
            l.write_half(inst, h, guard)
        };
        if name == "v_cvt_f16_f32" {
            let f = self.fsrc(inst, 0)?;
            return float_result(self, f);
        }
        if float2.contains(&name) {
            let (a, b) = (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?);
            let r = match name {
                "v_add_f16" => self.s.m.bin(c, Bin::Add, a, b),
                "v_sub_f16" => self.s.m.bin(c, Bin::Sub, a, b),
                "v_subrev_f16" => self.s.m.bin(c, Bin::Sub, b, a),
                "v_mul_f16" => self.s.m.bin(c, Bin::Mul, a, b),
                "v_max_f16" => self.max_min(true, a, b),
                _ => self.max_min(false, a, b),
            };
            return float_result(self, r);
        }
        if float3.contains(&name) {
            let (a, b) = (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?);
            let acc = if matches!(name, "v_fmac_f16" | "v_mac_f16") {
                // The accumulator is the destination's half that is written.
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let x = self.i32_of(inst.read(Reg::V(reg)).ok_or("an accumulator")?)?;
                let x = if v.opsel >> 3 & 1 != 0 {
                    let k16 = self.s.m.i32(16);
                    self.s.m.bin(c, Bin::LShr, x, k16)
                } else {
                    x
                };
                let m = self.s.m.i32(0xFFFF);
                let x = self.s.m.bin(c, Bin::And, x, m);
                self.s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x])
            } else {
                self.half_fsrc(inst, 2)?
            };
            let r = match name {
                // shortcut: fused f16 multiply-adds as FMad in f32 (the
                // product is exact; the sum rounds twice).
                "v_fma_f16" | "v_fmac_f16" | "v_mad_f16" | "v_mac_f16" => self.fmad(a, b, acc),
                "v_max3_f16" => {
                    let t = self.max_min(true, a, b);
                    self.max_min(true, t, acc)
                }
                "v_min3_f16" => {
                    let t = self.max_min(false, a, b);
                    self.max_min(false, t, acc)
                }
                _ => self.med3(a, b, acc),
            };
            return float_result(self, r);
        }
        if float1.contains(&name) {
            let r = match name {
                "v_cvt_f16_u16" | "v_cvt_f16_i16" => {
                    let mut x = self.half_src(inst, 0)?;
                    let op = if name == "v_cvt_f16_i16" {
                        let k16 = self.s.m.i32(16);
                        let t = self.s.m.bin(c, Bin::Shl, x, k16);
                        x = self.s.m.bin(c, Bin::AShr, t, k16);
                        Cast::SiToFp
                    } else {
                        Cast::UiToFp
                    };
                    self.s.m.cast(c, op, x, f32t)
                }
                "v_rcp_f16" => {
                    let a = self.half_fsrc(inst, 0)?;
                    let one = self.s.m.f32(1.0f32.to_bits());
                    self.s.m.bin(c, Bin::SDiv, one, a)
                }
                _ => {
                    let a = self.half_fsrc(inst, 0)?;
                    let op = match name {
                        "v_sqrt_f16" => 24,
                        "v_rsq_f16" => 25,
                        "v_log_f16" => 23,
                        "v_exp_f16" => 21,
                        "v_fract_f16" => 22,
                        "v_trunc_f16" => 29,
                        "v_floor_f16" => 27,
                        "v_ceil_f16" => 28,
                        "v_rndne_f16" => 26,
                        "v_sin_f16" => 13,
                        _ => 12,
                    };
                    match op {
                        12 | 13 => self.trig_turns(a, op == 12),
                        // Any f16 in (-2^-11, 0) has fract >= 1 - 2^-12; clamp to 0x3bff (1 - 2^-11).
                        22 => self.fract(a, 1.0 - 1.0 / 4096.0, 1.0 - 1.0 / 2048.0),
                        _ => self.unary(op, a),
                    }
                }
            };
            return float_result(self, r);
        }
        if matches!(name, "v_cvt_u16_f16" | "v_cvt_i16_f16") {
            if v.clamp || v.omod != 0 {
                return Err("modifiers on a 16-bit integer operation");
            }
            // Toward zero, saturating at the 16-bit range (infinities
            // included); NaN gives 0. Clamped in f32 first, where every
            // f16 is exact, so the conversion never leaves i32's range
            // (upstream PR #384's arithmetic; the source's abs and neg
            // modifiers are applied by `half_fsrc`, as before).
            let a = self.half_fsrc(inst, 0)?;
            let (lo, hi) = if name == "v_cvt_u16_f16" {
                (0.0f32, 65535.0f32)
            } else {
                (-32768.0, 32767.0)
            };
            let (lo, hi) = (self.s.m.f32(lo.to_bits()), self.s.m.f32(hi.to_bits()));
            let t = self.binary(35, a, lo);
            let t = self.binary(36, t, hi);
            let r = self.s.m.cast(c, Cast::FpToSi, t, i32t);
            let nan = self.is_nan_f32(a);
            let z = self.s.m.i32(0);
            let r = self.s.m.select(c, nan, z, r);
            return self.write_half(inst, r, guard);
        }
        if matches!(name, "v_cvt_norm_i16_f16" | "v_cvt_norm_u16_f16") {
            if v.clamp || v.omod != 0 {
                return Err("modifiers on a 16-bit integer operation");
            }
            let r = self.cvt_norm16(inst, name == "v_cvt_norm_i16_f16")?;
            return self.write_half(inst, r, guard);
        }
        // 16-bit integers: computed on the low halves, the low 16 bits kept.
        if v.clamp || v.omod != 0 || v.abs != 0 || v.neg != 0 {
            return Err("modifiers on a 16-bit integer operation");
        }
        let r = {
            let (mut a, mut b) = (self.half_src(inst, 0)?, self.half_src(inst, 1)?);
            let k16 = self.s.m.i32(16);
            let sext = |l: &mut Self, x: V| {
                let t = l.s.m.bin(c, Bin::Shl, x, k16);
                l.s.m.bin(c, Bin::AShr, t, k16)
            };
            if name.ends_with("_i16") {
                a = sext(self, a);
                b = sext(self, b);
            }
            let k15 = self.s.m.i32(15);
            match name {
                "v_add_nc_u16" => self.s.m.bin(c, Bin::Add, a, b),
                "v_sub_nc_u16" => self.s.m.bin(c, Bin::Sub, a, b),
                "v_subrev_nc_u16" => self.s.m.bin(c, Bin::Sub, b, a),
                "v_mul_lo_u16" => self.s.m.bin(c, Bin::Mul, a, b),
                "v_lshlrev_b16" | "v_lshrrev_b16" | "v_ashrrev_i16" => {
                    // src0 is the shift (4 bits), src1 the value.
                    let sh = self.s.m.bin(c, Bin::And, a, k15);
                    let x = if name == "v_ashrrev_i16" {
                        sext(self, b)
                    } else {
                        b
                    };
                    let op = match name {
                        "v_lshlrev_b16" => Bin::Shl,
                        "v_lshrrev_b16" => Bin::LShr,
                        _ => Bin::AShr,
                    };
                    self.s.m.bin(c, op, x, sh)
                }
                _ => {
                    let p = match name {
                        "v_max_u16" => pred::IUGT,
                        "v_min_u16" => pred::IULT,
                        "v_max_i16" => pred::SGT,
                        _ => pred::SLT,
                    };
                    let t = self.s.m.cmp(c, p, a, b);
                    self.s.m.select(c, t, a, b)
                }
            }
        };
        self.write_half(inst, r, guard)
    }

    /// `v_cvt_norm_i16_f16` / `v_cvt_norm_u16_f16`: the f16 source (with its
    /// abs/neg modifiers) clamped to [-1, 1] or [0, 1], times 32767 or 65535,
    /// rounded to nearest even once from the exact product; NaN gives 0.
    /// Worked on the f16's bits in integers, because in f32 the product
    /// (up to 26 significant bits) would round before the rounding to an
    /// integer.
    fn cvt_norm16(&mut self, inst: &Inst, signed: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let c = self.cur;
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let mut h = self.half_src(inst, 0)?;
        if v.abs & 1 != 0 {
            let m = k(self, 0x7FFF);
            h = self.s.m.bin(c, Bin::And, h, m);
        }
        if v.neg & 1 != 0 {
            let m = k(self, 0x8000);
            h = self.s.m.bin(c, Bin::Xor, h, m);
        }
        let scale = if signed { 0x7FFF } else { 0xFFFF };
        let (k0, k1, k10) = (k(self, 0), k(self, 1), k(self, 10));
        let mag_mask = k(self, 0x7FFF);
        let mag = self.s.m.bin(c, Bin::And, h, mag_mask);
        let k15 = k(self, 15);
        let neg = self.s.m.bin(c, Bin::LShr, h, k15);
        let neg = self.s.m.cmp(c, pred::NE, neg, k0);
        // |x| < 1: x = m * 2^-s with m < 2^11 and 11 <= s <= 24.
        let exp = self.s.m.bin(c, Bin::LShr, mag, k10);
        let man_mask = k(self, 0x3FF);
        let man = self.s.m.bin(c, Bin::And, mag, man_mask);
        let implicit = k(self, 0x400);
        let normal = self.s.m.bin(c, Bin::Or, man, implicit);
        let sub = self.s.m.cmp(c, pred::EQ, exp, k0);
        let m = self.s.m.select(c, sub, man, normal);
        let k25 = k(self, 25);
        let s_norm = self.s.m.bin(c, Bin::Sub, k25, exp);
        let k24 = k(self, 24);
        let sh = self.s.m.select(c, sub, k24, s_norm);
        let ks = k(self, scale);
        let p = self.s.m.bin(c, Bin::Mul, m, ks);
        let q = self.s.m.bin(c, Bin::LShr, p, sh);
        let one_s = self.s.m.bin(c, Bin::Shl, k1, sh);
        let low_mask = self.s.m.bin(c, Bin::Sub, one_s, k1);
        let rem = self.s.m.bin(c, Bin::And, p, low_mask);
        let half = self.s.m.bin(c, Bin::LShr, one_s, k1);
        let above = self.s.m.cmp(c, pred::IUGT, rem, half);
        let tie = self.s.m.cmp(c, pred::EQ, rem, half);
        let odd = self.s.m.bin(c, Bin::And, q, k1);
        let odd = self.s.m.cmp(c, pred::NE, odd, k0);
        let tie_up = self.s.m.bin(c, Bin::And, tie, odd);
        let up = self.s.m.bin(c, Bin::Or, above, tie_up);
        let r = self.s.m.select(c, up, k1, k0);
        let r = self.s.m.bin(c, Bin::Add, q, r);
        // |x| >= 1 (and infinity) saturates; NaN gives 0.
        let one_h = k(self, 0x3C00);
        let big = self.s.m.cmp(c, pred::IUGE, mag, one_h);
        let r = self.s.m.select(c, big, ks, r);
        let inf = k(self, 0x7C00);
        let nan = self.s.m.cmp(c, pred::IUGT, mag, inf);
        let r = self.s.m.select(c, nan, k0, r);
        let r = if signed {
            let n = self.s.m.bin(c, Bin::Sub, k0, r);
            self.s.m.select(c, neg, n, r)
        } else {
            self.s.m.select(c, neg, k0, r)
        };
        let m16 = k(self, 0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, r, m16))
    }

    /// Half `high` of source `k` of a packed (VOP3P) operation, in the low
    /// 16 bits: op_sel picks the half the low result reads, op_sel_hi the
    /// half the high result reads. Packed integer instructions see the f32
    /// bits of an inline float constant.
    fn packed_src(&mut self, inst: &Inst, k: usize, high: bool, float: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let sel = if high { v.opsel_hi } else { v.opsel } >> k & 1 != 0;
        let x = if float {
            self.f16_operand(inst, &op)?
        } else {
            self.operand(inst, &op)?
        };
        let c = self.cur;
        let x = if sel {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// Half `high` of source `k` of `v_pk_fmac_f16`, in the low 16 bits: a
    /// VOP2 operation (no op_sel) whose third source is its destination.
    fn fmac_half(&mut self, inst: &Inst, k: usize, high: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = if k == 2 { v.dst } else { v.src.get(k).copied() };
        let op = op.ok_or("a missing operand")?;
        // Inline constants have an encoding-specific high half: refused. A
        // 32-bit literal is accepted only when its two halves are equal. The
        // hardware either uses the literal as a whole dword or repeats its low
        // half into the high lane; with equal halves both readings give the
        // same operand, so the translation is exact without settling which
        // one the hardware does. Both programs that use this (218_..002b5e00
        // and 218_..002b6500) carry 0x31d731d7.
        match op {
            Operand::Const(_) => return Err("a constant operand of v_pk_fmac_f16"),
            Operand::Literal(x) if x >> 16 != x & 0xFFFF => {
                return Err("a constant operand of v_pk_fmac_f16");
            }
            _ => {}
        }
        let x = self.operand(inst, &op)?;
        let c = self.cur;
        let x = if high {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// Packed 16-bit operations (`v_pk_*`): each half computed as the
    /// 16-bit operation does, f16 through f32 as in [`Self::valu16`].
    fn packed16(&mut self, inst: &Inst, op: &str, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let float = op.ends_with("_f16");
        let n = match op {
            "fma_f16" | "fmac_f16" | "mad_u16" | "mad_i16" => 3,
            "add_f16" | "mul_f16" | "min_f16" | "max_f16" | "add_u16" | "sub_u16" | "add_i16"
            | "sub_i16" | "mul_lo_u16" | "lshlrev_b16" | "lshrrev_b16" | "ashrrev_i16"
            | "max_u16" | "min_u16" | "max_i16" | "min_i16" => 2,
            _ => return Err("a packed 16-bit operation"),
        };
        if v.omod != 0 || !float && (v.clamp || v.neg != 0 || v.neg_hi != 0) {
            return Err("modifiers on a packed integer operation");
        }
        let c = self.cur;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let mut halves = Vec::new();
        for high in [false, true] {
            let mut xs = Vec::new();
            for k in 0..n {
                let h = if op == "fmac_f16" {
                    self.fmac_half(inst, k, high)?
                } else {
                    self.packed_src(inst, k, high, float)?
                };
                if float {
                    let mut f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
                    let neg = if high { v.neg_hi } else { v.neg };
                    if neg >> k & 1 != 0 {
                        let z = self.s.m.f32(0x8000_0000);
                        f = self.s.m.bin(c, Bin::Sub, z, f);
                    }
                    xs.push(f);
                } else {
                    xs.push(h);
                }
            }
            let r = if float {
                let mut f = match op {
                    "add_f16" => self.s.m.bin(c, Bin::Add, xs[0], xs[1]),
                    "mul_f16" => self.s.m.bin(c, Bin::Mul, xs[0], xs[1]),
                    "min_f16" => self.max_min(false, xs[0], xs[1]),
                    "max_f16" => self.max_min(true, xs[0], xs[1]),
                    // shortcut: FMad in f32, as v_fma_f16.
                    _ => self.fmad(xs[0], xs[1], xs[2]),
                };
                if v.clamp {
                    f = self.unary(7, f);
                }
                self.s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
            } else {
                let k16 = self.s.m.i32(16);
                let sext = |l: &mut Self, x: V| {
                    let t = l.s.m.bin(c, Bin::Shl, x, k16);
                    l.s.m.bin(c, Bin::AShr, t, k16)
                };
                if op.ends_with("_i16") {
                    for x in &mut xs {
                        *x = sext(self, *x);
                    }
                }
                let k15 = self.s.m.i32(15);
                match op {
                    "add_u16" | "add_i16" => self.s.m.bin(c, Bin::Add, xs[0], xs[1]),
                    "sub_u16" | "sub_i16" => self.s.m.bin(c, Bin::Sub, xs[0], xs[1]),
                    "mul_lo_u16" => self.s.m.bin(c, Bin::Mul, xs[0], xs[1]),
                    "mad_u16" | "mad_i16" => {
                        let m = self.s.m.bin(c, Bin::Mul, xs[0], xs[1]);
                        self.s.m.bin(c, Bin::Add, m, xs[2])
                    }
                    "lshlrev_b16" | "lshrrev_b16" | "ashrrev_i16" => {
                        let sh = self.s.m.bin(c, Bin::And, xs[0], k15);
                        let o = match op {
                            "lshlrev_b16" => Bin::Shl,
                            "lshrrev_b16" => Bin::LShr,
                            _ => Bin::AShr,
                        };
                        let x = if op == "ashrrev_i16" {
                            sext(self, xs[1])
                        } else {
                            xs[1]
                        };
                        self.s.m.bin(c, o, x, sh)
                    }
                    _ => {
                        let p = match op {
                            "max_u16" => pred::IUGT,
                            "min_u16" => pred::IULT,
                            "max_i16" => pred::SGT,
                            _ => pred::SLT,
                        };
                        let t = self.s.m.cmp(c, p, xs[0], xs[1]);
                        self.s.m.select(c, t, xs[0], xs[1])
                    }
                }
            };
            let m = self.s.m.i32(0xFFFF);
            halves.push(self.s.m.bin(c, Bin::And, r, m));
        }
        let k16 = self.s.m.i32(16);
        let hi = self.s.m.bin(c, Bin::Shl, halves[1], k16);
        let r = self.s.m.bin(c, Bin::Or, halves[0], hi);
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a packed result outside a VGPR");
        };
        self.write(inst, Reg::V(reg), r, guard);
        Ok(())
    }

    fn integer(&mut self, inst: &Inst, name: &'static str) -> Result<V, Why> {
        let c = self.cur;
        let s = |l: &mut Self, k| l.src(inst, k);
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let m31 = |l: &mut Self, x: V| {
            let k31 = l.s.m.i32(31);
            l.s.m.bin(c, Bin::And, x, k31)
        };
        Ok(match name {
            "v_and_b32" | "v_or_b32" | "v_xor_b32" | "v_add_nc_u32" | "v_sub_nc_u32"
            | "v_subrev_nc_u32" | "v_mul_lo_u32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let (op, a, b) = match name {
                    "v_and_b32" => (Bin::And, a, b),
                    "v_or_b32" => (Bin::Or, a, b),
                    "v_xor_b32" => (Bin::Xor, a, b),
                    "v_add_nc_u32" => (Bin::Add, a, b),
                    "v_sub_nc_u32" => (Bin::Sub, a, b),
                    "v_subrev_nc_u32" => (Bin::Sub, b, a),
                    _ => (Bin::Mul, a, b),
                };
                let r = self.s.m.bin(c, op, a, b);
                // `clamp` on these unsigned adds and subtracts saturates (the
                // ISA): a sum that wraps is 0xFFFFFFFF, a difference below
                // zero is 0 (P.4: `v_sub_nc_u32 … clamp`, 14 programs).
                let clamp = matches!(&inst.fields, Fields::Valu(f) if f.clamp);
                if clamp && matches!(op, Bin::Add | Bin::Sub) && name != "v_mul_lo_u32" {
                    if op == Bin::Add {
                        let wrapped = self.s.m.cmp(c, pred::IULT, r, a);
                        let top = k(self, u32::MAX);
                        self.s.m.select(c, wrapped, top, r)
                    } else {
                        let below = self.s.m.cmp(c, pred::IULT, a, b);
                        let z = k(self, 0);
                        self.s.m.select(c, below, z, r)
                    }
                } else {
                    r
                }
            }
            "v_xnor_b32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let x = self.s.m.bin(c, Bin::Xor, a, b);
                let ones = k(self, u32::MAX);
                self.s.m.bin(c, Bin::Xor, x, ones)
            }
            "v_not_b32" => {
                let a = s(self, 0)?;
                let ones = k(self, u32::MAX);
                self.s.m.bin(c, Bin::Xor, a, ones)
            }
            "v_lshlrev_b32" | "v_lshrrev_b32" | "v_ashrrev_i32" => {
                let (sh, a) = (s(self, 0)?, s(self, 1)?);
                let sh = m31(self, sh);
                let op = match name {
                    "v_lshlrev_b32" => Bin::Shl,
                    "v_lshrrev_b32" => Bin::LShr,
                    _ => Bin::AShr,
                };
                self.s.m.bin(c, op, a, sh)
            }
            "v_lshl_add_u32" | "v_lshl_or_b32" | "v_add_lshl_u32" | "v_and_or_b32"
            | "v_or3_b32" | "v_xad_u32" | "v_add3_u32" | "v_xor3_b32" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                match name {
                    "v_lshl_add_u32" | "v_lshl_or_b32" => {
                        let b = m31(self, b);
                        let t = self.s.m.bin(c, Bin::Shl, a, b);
                        let op = if name == "v_lshl_add_u32" {
                            Bin::Add
                        } else {
                            Bin::Or
                        };
                        self.s.m.bin(c, op, t, d)
                    }
                    "v_add_lshl_u32" => {
                        let t = self.s.m.bin(c, Bin::Add, a, b);
                        let d = m31(self, d);
                        self.s.m.bin(c, Bin::Shl, t, d)
                    }
                    _ => {
                        let (o1, o2) = match name {
                            "v_and_or_b32" => (Bin::And, Bin::Or),
                            "v_or3_b32" => (Bin::Or, Bin::Or),
                            "v_xad_u32" => (Bin::Xor, Bin::Add),
                            "v_add3_u32" => (Bin::Add, Bin::Add),
                            _ => (Bin::Xor, Bin::Xor),
                        };
                        let t = self.s.m.bin(c, o1, a, b);
                        self.s.m.bin(c, o2, t, d)
                    }
                }
            }
            "v_mul_u32_u24" | "v_mul_i32_i24" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let (sh, op) = (
                    k(self, 8),
                    if name == "v_mul_i32_i24" {
                        Bin::AShr
                    } else {
                        Bin::LShr
                    },
                );
                let a = self.s.m.bin(c, Bin::Shl, a, sh);
                let a = self.s.m.bin(c, op, a, sh);
                let b = self.s.m.bin(c, Bin::Shl, b, sh);
                let b = self.s.m.bin(c, op, b, sh);
                self.s.m.bin(c, Bin::Mul, a, b)
            }
            "v_mul_hi_u32_u24" | "v_mul_hi_i32_i24" => {
                // The high dword of the same 48-bit product: the low 24 bits
                // of each operand, zero- or sign-extended, multiplied.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let signed = name == "v_mul_hi_i32_i24";
                let (sh, op) = (k(self, 8), if signed { Bin::AShr } else { Bin::LShr });
                let a = self.s.m.bin(c, Bin::Shl, a, sh);
                let a = self.s.m.bin(c, op, a, sh);
                let b = self.s.m.bin(c, Bin::Shl, b, sh);
                let b = self.s.m.bin(c, op, b, sh);
                self.mul_hi(a, b, signed)
            }
            "v_bfe_u32" | "v_bfe_i32" => {
                let (a, off, w) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let w = m31(self, w);
                self.bfe(a, off, w, name == "v_bfe_i32")
            }
            "v_bfi_b32" => {
                let (m, a, b) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let ones = k(self, u32::MAX);
                let nm = self.s.m.bin(c, Bin::Xor, m, ones);
                let x = self.s.m.bin(c, Bin::And, m, a);
                let y = self.s.m.bin(c, Bin::And, nm, b);
                self.s.m.bin(c, Bin::Or, x, y)
            }
            "v_max_i32" | "v_min_i32" | "v_max_u32" | "v_min_u32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let p = match name {
                    "v_max_i32" => pred::SGT,
                    "v_min_i32" => pred::SLT,
                    "v_max_u32" => pred::IUGT,
                    _ => pred::IULT,
                };
                let t = self.s.m.cmp(c, p, a, b);
                self.s.m.select(c, t, a, b)
            }
            "v_mul_hi_u32" | "v_mul_hi_i32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                self.mul_hi(a, b, name == "v_mul_hi_i32")
            }
            "v_alignbit_b32" | "v_alignbyte_b32" => {
                // The low dword of {a, b} >> shift.
                let (a, b, sh) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let sh = if name == "v_alignbyte_b32" {
                    let three = k(self, 3);
                    let t = self.s.m.bin(c, Bin::And, sh, three);
                    let k3 = k(self, 3);
                    self.s.m.bin(c, Bin::Shl, t, k3)
                } else {
                    m31(self, sh)
                };
                let k32 = k(self, 32);
                let lo = self.s.m.bin(c, Bin::LShr, b, sh);
                let left = self.s.m.bin(c, Bin::Sub, k32, sh);
                let left = m31(self, left);
                let hi = self.s.m.bin(c, Bin::Shl, a, left);
                let zero = k(self, 0);
                let none = self.s.m.cmp(c, pred::EQ, sh, zero);
                let hi = self.s.m.select(c, none, zero, hi);
                self.s.m.bin(c, Bin::Or, lo, hi)
            }
            "v_bfrev_b32" => {
                let a = s(self, 0)?;
                self.s
                    .op(c, "unary.i32", Attr::ReadNone, self.s.t.i32, 30, &[a])
            }
            "v_bcnt_u32_b32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let n = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 31, &[a]);
                self.s.m.bin(c, Bin::Add, n, b)
            }
            "v_mad_u32_u16" | "v_mad_i32_i16" => {
                // The low 16 bits of each factor (zero- or sign-extended),
                // times, plus src2. With op_sel (a high half) or clamp:
                // refused, not guessed.
                // op_sel bit k: the high half of factor k. Clamp: refused.
                let opsel = match &inst.fields {
                    Fields::Valu(v) if v.clamp => return Err("a clamped 16-bit multiply-add"),
                    Fields::Valu(v) => v.opsel,
                    _ => 0,
                };
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let (sh, op) = (
                    k(self, 16),
                    if name == "v_mad_i32_i16" {
                        Bin::AShr
                    } else {
                        Bin::LShr
                    },
                );
                // A factor's half, extended: the high half shifted down; the
                // low half shifted up first.
                let half = |me: &mut Self, x, high: bool| {
                    let x = if high {
                        x
                    } else {
                        me.s.m.bin(c, Bin::Shl, x, sh)
                    };
                    me.s.m.bin(c, op, x, sh)
                };
                let a = half(self, a, opsel & 1 != 0);
                let b = half(self, b, opsel & 2 != 0);
                let m = self.s.m.bin(c, Bin::Mul, a, b);
                self.s.m.bin(c, Bin::Add, m, d)
            }
            "v_mad_u32_u24" | "v_mad_i32_i24" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let (sh, op) = (
                    k(self, 8),
                    if name == "v_mad_i32_i24" {
                        Bin::AShr
                    } else {
                        Bin::LShr
                    },
                );
                let a = self.s.m.bin(c, Bin::Shl, a, sh);
                let a = self.s.m.bin(c, op, a, sh);
                let b = self.s.m.bin(c, Bin::Shl, b, sh);
                let b = self.s.m.bin(c, op, b, sh);
                let m = self.s.m.bin(c, Bin::Mul, a, b);
                self.s.m.bin(c, Bin::Add, m, d)
            }
            "v_sad_u8" | "v_sad_hi_u8" | "v_sad_u16" | "v_sad_u32" | "v_msad_u8" => {
                // src2 plus the sum of the unsigned differences |a - b| of
                // the operands' bytes, halves or whole dwords, wrapping at 32
                // bits. v_sad_hi_u8 adds the sum shifted to the high half;
                // v_msad_u8 leaves out a byte whose mask byte (src1) is 0.
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let (width, parts) = match name {
                    "v_sad_u16" => (16, 2),
                    "v_sad_u32" => (32, 1),
                    _ => (8, 4),
                };
                let zero = k(self, 0);
                let mut sum = zero;
                for i in 0..parts {
                    let (mut x, mut y) = (a, b);
                    if width < 32 {
                        let (sh, mask) = (k(self, width * i), k(self, (1 << width) - 1));
                        x = self.s.m.bin(c, Bin::LShr, x, sh);
                        x = self.s.m.bin(c, Bin::And, x, mask);
                        y = self.s.m.bin(c, Bin::LShr, y, sh);
                        y = self.s.m.bin(c, Bin::And, y, mask);
                    }
                    let above = self.s.m.cmp(c, pred::IUGT, x, y);
                    let hi = self.s.m.select(c, above, x, y);
                    let lo = self.s.m.select(c, above, y, x);
                    let mut diff = self.s.m.bin(c, Bin::Sub, hi, lo);
                    if name == "v_msad_u8" {
                        let masked = self.s.m.cmp(c, pred::NE, y, zero);
                        diff = self.s.m.select(c, masked, diff, zero);
                    }
                    sum = self.s.m.bin(c, Bin::Add, sum, diff);
                }
                if name == "v_sad_hi_u8" {
                    let k16 = k(self, 16);
                    sum = self.s.m.bin(c, Bin::Shl, sum, k16);
                }
                self.s.m.bin(c, Bin::Add, sum, d)
            }
            "v_min3_i32" | "v_max3_i32" | "v_min3_u32" | "v_max3_u32" | "v_med3_i32"
            | "v_med3_u32" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let signed = name.ends_with("i32");
                let (lt, gt) = if signed {
                    (pred::SLT, pred::SGT)
                } else {
                    (pred::IULT, pred::IUGT)
                };
                let pick = |l: &mut Self, p, x, y| {
                    let t = l.s.m.cmp(c, p, x, y);
                    l.s.m.select(c, t, x, y)
                };
                match &name[2..6] {
                    "min3" => {
                        let t = pick(self, lt, a, b);
                        pick(self, lt, t, d)
                    }
                    "max3" => {
                        let t = pick(self, gt, a, b);
                        pick(self, gt, t, d)
                    }
                    _ => {
                        let lo = pick(self, lt, a, b);
                        let hi = pick(self, gt, a, b);
                        let t = pick(self, lt, hi, d);
                        pick(self, gt, lo, t)
                    }
                }
            }
            "v_perm_b32" => {
                // Byte i of the result is byte S of {src0, src1} (src1 the
                // low dword) for selector byte S below 8; 8-11 repeat the
                // sign of bytes 1 and 3 of src1, then of src0; 12 is 0x00,
                // higher 0xFF.
                let Fields::Valu(v) = &inst.fields else {
                    unreachable!()
                };
                let sel = match v.src.get(2) {
                    Some(&Operand::Literal(x)) => x,
                    Some(&Operand::Const(k)) => crate::resource::inline(k).ok_or(name)?,
                    _ => {
                        // A computed selector: each byte picked at run time.
                        let (a, b, sv) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                        let mut r = k(self, 0);
                        for i in 0..4u32 {
                            let (sh, ff) = (k(self, 8 * i), k(self, 0xFF));
                            let sel = self.s.m.bin(c, Bin::LShr, sv, sh);
                            let sel = self.s.m.bin(c, Bin::And, sel, ff);
                            // Select a dword and a byte within it.
                            // Later selects handle codes 8 and above.
                            let four = k(self, 4);
                            let zero = k(self, 0);
                            let high = self.s.m.bin(c, Bin::And, sel, four);
                            let high = self.s.m.cmp(c, pred::NE, high, zero);
                            let word = self.s.m.select(c, high, a, b);
                            let three = k(self, 3);
                            let index = self.s.m.bin(c, Bin::And, sel, three);
                            let bits = self.s.m.bin(c, Bin::Shl, index, three);
                            let x = self.s.m.bin(c, Bin::LShr, word, bits);
                            let mut byte = self.s.m.bin(c, Bin::And, x, ff);
                            // 8-11: the sign of bytes 1, 3 of src1, then of src0.
                            for (n, src, bit) in [(8, b, 15), (9, b, 31), (10, a, 15), (11, a, 31)]
                            {
                                let left = k(self, 31 - bit);
                                let t = self.s.m.bin(c, Bin::Shl, src, left);
                                let k31 = k(self, 31);
                                let t = self.s.m.bin(c, Bin::AShr, t, k31);
                                let t = self.s.m.bin(c, Bin::And, t, ff);
                                let kn = k(self, n);
                                let is = self.s.m.cmp(c, pred::EQ, sel, kn);
                                byte = self.s.m.select(c, is, t, byte);
                            }
                            let (k12, z) = (k(self, 12), k(self, 0));
                            let is12 = self.s.m.cmp(c, pred::EQ, sel, k12);
                            byte = self.s.m.select(c, is12, z, byte);
                            let above = self.s.m.cmp(c, pred::IUGT, sel, k12);
                            byte = self.s.m.select(c, above, ff, byte);
                            let at = k(self, 8 * i);
                            let byte = self.s.m.bin(c, Bin::Shl, byte, at);
                            r = self.s.m.bin(c, Bin::Or, r, byte);
                        }
                        return Ok(r);
                    }
                };
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let mut r = k(self, 0);
                for i in 0..4 {
                    let pick = sel >> (8 * i) & 0xFF;
                    let byte = match pick {
                        0..=7 => {
                            let (src, n) = if pick < 4 { (b, pick) } else { (a, pick - 4) };
                            let sh = k(self, 8 * n);
                            let t = self.s.m.bin(c, Bin::LShr, src, sh);
                            let ff = k(self, 0xFF);
                            self.s.m.bin(c, Bin::And, t, ff)
                        }
                        8..=11 => {
                            let src = if pick < 10 { b } else { a };
                            let bit = if pick % 2 == 0 { 15 } else { 31 };
                            let left = k(self, 31 - bit);
                            let t = self.s.m.bin(c, Bin::Shl, src, left);
                            let k31 = k(self, 31);
                            let t = self.s.m.bin(c, Bin::AShr, t, k31);
                            let ff = k(self, 0xFF);
                            self.s.m.bin(c, Bin::And, t, ff)
                        }
                        12 => continue,
                        _ => k(self, 0xFF),
                    };
                    let at = k(self, 8 * i);
                    let byte = self.s.m.bin(c, Bin::Shl, byte, at);
                    r = self.s.m.bin(c, Bin::Or, r, byte);
                }
                r
            }
            "v_bfm_b32" => {
                // ((1 << src0[4:0]) - 1) << src1[4:0]
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let one = k(self, 1);
                let (a, b) = (m31(self, a), m31(self, b));
                let m = self.s.m.bin(c, Bin::Shl, one, a);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                self.s.m.bin(c, Bin::Shl, m, b)
            }
            "v_cvt_pk_u8_f32" => {
                // src0 rounded to nearest even and saturated to a byte, into
                // byte src1[1:0] of src2.
                let f = self.fsrc(inst, 0)?;
                let (b, d) = (s(self, 1)?, s(self, 2)?);
                let f = self.unary(26, f);
                let (zero, max) = (self.s.m.f32(0), self.s.m.f32(255.0f32.to_bits()));
                let f = self.binary(35, f, zero);
                let f = self.binary(36, f, max);
                let x = self.s.m.cast(c, Cast::FpToUi, f, self.s.t.i32);
                let (three, k3) = (k(self, 3), k(self, 3));
                let sh = self.s.m.bin(c, Bin::And, b, three);
                let sh = self.s.m.bin(c, Bin::Shl, sh, k3);
                let x = self.s.m.bin(c, Bin::Shl, x, sh);
                let ff = k(self, 0xFF);
                let hole = self.s.m.bin(c, Bin::Shl, ff, sh);
                let ones = k(self, u32::MAX);
                let hole = self.s.m.bin(c, Bin::Xor, hole, ones);
                let d = self.s.m.bin(c, Bin::And, d, hole);
                self.s.m.bin(c, Bin::Or, d, x)
            }
            "v_cvt_pk_u16_u32" | "v_cvt_pk_i16_i32" => {
                // Two 32-bit integers, each saturated to 16 bits, src0 into the low half and
                // src1 into the high half: unsigned to [0, 65535], signed to [-32768, 32767].
                // Where the definition comes from (public sources): Mesa's NIR defines
                // `pack_uint_2x16` as min(x, 65535) per half and `pack_sint_2x16` as
                // clamp(x, -32768, 32767) per half, x low and y high (`nir_opcodes.py`,
                // `util/format/format_utils.h`), and folds constants by that definition; ACO
                // selects exactly these two instructions for them with x as src0
                // (`aco_select_nir_alu.cpp`), and its pixel export epilog relies on their own
                // saturation for 16-bit integer targets, clamping by hand only for 8- and 10-bit
                // ones (`aco_select_ps_epilog.cpp`). Integer saturation has no rounding and no
                // NaN, so nothing else is left open. Source modifiers are refused by `src`, clamp
                // and omod by `write_i`; op_sel, which these 32-bit sources do not define, here.
                // (`v_cvt_pknorm_u16_f32` and `v_cvt_pknorm_i16_f32` stay refused: their NaN
                // result and whether they round the exact product are not established;
                // docs/royale/p4-1c8-code.md.)
                let Fields::Valu(v) = &inst.fields else {
                    unreachable!()
                };
                if v.opsel != 0 {
                    return Err("op_sel on a 32-bit integer pack");
                }
                // `VICTORY_PACK16=0`: refused as before (an A/B in game: some title
                // shader outside 0x1c8 uses them too, and the arms of the player
                // looked wrong after they went in, 28 Nov; not yet tied to them).
                static PACK16: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
                    crate::envs::var_os("VICTORY_PACK16").is_none_or(|v| v != "0")
                });
                if !*PACK16 {
                    return Err(name);
                }
                let signed = name == "v_cvt_pk_i16_i32";
                let mut r = k(self, 0);
                for (n, at) in [(0, 0u32), (1, 16)] {
                    let x = s(self, n)?;
                    let x = if signed {
                        let (lo, hi) = (k(self, 0xFFFF_8000), k(self, 0x7FFF));
                        let below = self.s.m.cmp(c, pred::SLT, x, lo);
                        let x = self.s.m.select(c, below, lo, x);
                        let above = self.s.m.cmp(c, pred::SGT, x, hi);
                        self.s.m.select(c, above, hi, x)
                    } else {
                        let top = k(self, 0xFFFF);
                        let above = self.s.m.cmp(c, pred::IUGT, x, top);
                        self.s.m.select(c, above, top, x)
                    };
                    let (half, at) = (k(self, 0xFFFF), k(self, at));
                    let x = self.s.m.bin(c, Bin::And, x, half);
                    let x = self.s.m.bin(c, Bin::Shl, x, at);
                    r = self.s.m.bin(c, Bin::Or, r, x);
                }
                r
            }
            "v_ffbl_b32" => {
                // -1 for zero, as DXIL's first-bit-low.
                let a = s(self, 0)?;
                self.s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 32, &[a])
            }
            "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => {
                // Bits of the mask's low (high) half below this lane, plus src1:
                // with an all-ones mask, the lane index.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                // Mesh lanes are the console's by construction; pixel and
                // vertex lanes are the host's, as their masks are.
                if self.mask_data == MaskData::Host {
                    // Host lanes: the mask must be one (a ballot) or all lanes.
                    let Fields::Valu(v) = &inst.fields else {
                        unreachable!()
                    };
                    let host = match v.src.first() {
                        Some(&Operand::Const(193)) => true,
                        Some(&Operand::Scalar { code, .. }) => {
                            inst.read(Reg::S(code)).is_some_and(|m| {
                                self.x.st.masks.contains_key(&m) || self.x.st.highs.contains_key(&m)
                            })
                        }
                        _ => false,
                    };
                    if !host {
                        return Err("v_mbcnt of a mask that is no ballot (console lane layout)");
                    }
                    self.s.flags |= flags::WAVE_OPS;
                } else if self.s.mesh.is_none() {
                    self.cross_lane(false)?;
                }
                let lane = self.console_lane();
                let below = if name == "v_mbcnt_lo_u32_b32" {
                    lane
                } else {
                    let (k32, z) = (k(self, 32), k(self, 0));
                    let t = self.s.m.bin(c, Bin::Sub, lane, k32);
                    let low = self.s.m.cmp(c, pred::IULT, lane, k32);
                    self.s.m.select(c, low, z, t)
                };
                // (1 << below) - 1, all ones from 32 on.
                let (one, k32, ones) = (k(self, 1), k(self, 32), k(self, u32::MAX));
                let sh = m31(self, below);
                let m = self.s.m.bin(c, Bin::Shl, one, sh);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                let full = self.s.m.cmp(c, pred::IUGE, below, k32);
                let m = self.s.m.select(c, full, ones, m);
                let x = self.s.m.bin(c, Bin::And, a, m);
                let n = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 31, &[x]);
                self.s.m.bin(c, Bin::Add, n, b)
            }
            _ => return Err(name),
        })
    }

    fn compare(&mut self, inst: &Inst, rest: &str) -> Result<(), Why> {
        let (op, ty) = rest.rsplit_once('_').ok_or("a compare")?;
        let c = self.cur;
        let r = match ty {
            "f16" | "f32" | "f64" if op == "class" => {
                // Bit k of src1 tests class k: signalling NaN, quiet NaN,
                // -inf, -normal, -denormal, -0, +0, +denormal, +normal, +inf.
                let (x, lo, exp_sh, sign_sh, exp_mask) = match ty {
                    "f16" => {
                        let Fields::Valu(v) = &inst.fields else {
                            unreachable!()
                        };
                        let mut h = self.half_src(inst, 0)?;
                        if v.abs & 1 != 0 {
                            let m = self.s.m.i32(0x7FFF);
                            h = self.s.m.bin(c, Bin::And, h, m);
                        }
                        if v.neg & 1 != 0 {
                            let s = self.s.m.i32(0x8000);
                            h = self.s.m.bin(c, Bin::Xor, h, s);
                        }
                        (h, None, 10, 15, 0x1F)
                    }
                    "f64" => {
                        let (lo, hi) = self.f64_pair(inst, 0)?;
                        (hi, Some(lo), 20, 31, 0x7FF)
                    }
                    _ => {
                        let x = self.fsrc(inst, 0)?;
                        (self.as_int(x), None, 23, 31, 0xFF)
                    }
                };
                let mask = self.src(inst, 1)?;
                let k = |l: &mut Self, v: u32| l.s.m.i32(v);
                let (k_exp, k_sign, k_emax, mant, quiet) = (
                    k(self, exp_sh),
                    k(self, sign_sh),
                    k(self, exp_mask),
                    k(self, (1 << exp_sh) - 1),
                    k(self, 1 << (exp_sh - 1)),
                );
                let e = self.s.m.bin(c, Bin::LShr, x, k_exp);
                let e = self.s.m.bin(c, Bin::And, e, k_emax);
                let mut m = self.s.m.bin(c, Bin::And, x, mant);
                if let Some(lo) = lo {
                    // Test the full binary64 fraction for zero using two i32 words.
                    m = self.s.m.bin(c, Bin::Or, m, lo);
                }
                let neg = self.s.m.bin(c, Bin::LShr, x, k_sign);
                let zero = k(self, 0);
                let (e0, emax) = (
                    self.s.m.cmp(c, pred::EQ, e, zero),
                    self.s.m.cmp(c, pred::EQ, e, k_emax),
                );
                let m0 = self.s.m.cmp(c, pred::EQ, m, zero);
                let q = self.s.m.bin(c, Bin::And, x, quiet);
                let q = self.s.m.cmp(c, pred::NE, q, zero);
                // Positive classes 6-9; negative ones are 11 minus those.
                let (normal, inf, zero_c, denorm) =
                    (k(self, 8), k(self, 9), k(self, 6), k(self, 7));
                let t = self.s.m.select(c, m0, zero_c, denorm);
                let t = self.s.m.select(c, e0, t, normal);
                let t = self.s.m.select(c, emax, inf, t);
                let eleven = k(self, 11);
                let mirrored = self.s.m.bin(c, Bin::Sub, eleven, t);
                let is_neg = self.s.m.cmp(c, pred::NE, neg, zero);
                let t = self.s.m.select(c, is_neg, mirrored, t);
                let (one, snan) = (k(self, 1), k(self, 0));
                let nan_class = self.s.m.select(c, q, one, snan);
                let yes = self.s.m.bool(true);
                let nan = self.s.m.bin(c, Bin::Xor, m0, yes);
                let nan = self.s.m.bin(c, Bin::And, nan, emax);
                let t = self.s.m.select(c, nan, nan_class, t);
                let bit = self.s.m.bin(c, Bin::LShr, mask, t);
                let bit = self.s.m.bin(c, Bin::And, bit, one);
                self.s.m.cmp(c, pred::NE, bit, zero)
            }
            "f32" | "f16" => {
                let (a, b) = if ty == "f16" {
                    (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?)
                } else {
                    (self.fsrc(inst, 0)?, self.fsrc(inst, 1)?)
                };
                if op == "lg" {
                    // Ordered and not equal, false for a NaN, as `olt | ogt`.
                    // `fcmp one` means the same, but the AMD D3D12 driver
                    // runs it as unordered (true for a NaN) where NVIDIA
                    // and WARP do not; olt and ogt agree on all three.
                    let lt = self.s.m.cmp(c, pred::OLT, a, b);
                    let gt = self.s.m.cmp(c, pred::OGT, a, b);
                    self.s.m.bin(c, Bin::Or, lt, gt)
                } else {
                    let p = match op {
                        "f" => pred::FALSE,
                        "lt" => pred::OLT,
                        "eq" => pred::OEQ,
                        "le" => pred::OLE,
                        "gt" => pred::OGT,
                        "ge" => pred::OGE,
                        "o" => pred::ORD,
                        "u" => pred::UNO,
                        "nge" => pred::ULT,
                        "nlg" => pred::UEQ,
                        "ngt" => pred::ULE,
                        "nle" => pred::UGT,
                        "neq" => pred::UNE,
                        "nlt" => pred::UGE,
                        "tru" => pred::TRUE,
                        _ => return Err(inst.name()),
                    };
                    self.s.m.cmp(c, p, a, b)
                }
            }
            "u64" | "i64" => {
                if matches!(op, "f" | "t") {
                    self.lane(inst, Some(op == "t"));
                    return Ok(());
                }
                let (a, b) = (self.src64(inst, 0)?, self.src64(inst, 1)?);
                let signed = ty == "i64";
                let p = match op {
                    "eq" => pred::EQ,
                    "ne" | "lg" => pred::NE,
                    "lt" if signed => pred::SLT,
                    "le" if signed => pred::SLE,
                    "gt" if signed => pred::SGT,
                    "ge" if signed => pred::SGE,
                    "lt" => pred::IULT,
                    "le" => pred::IULE,
                    "gt" => pred::IUGT,
                    "ge" => pred::IUGE,
                    _ => return Err("a 64-bit compare"),
                };
                self.s.m.cmp(c, p, a, b)
            }
            "u32" | "i32" | "u16" | "i16" => {
                let (a, b) = if ty.ends_with("16") {
                    let (mut a, mut b) = (self.half_src(inst, 0)?, self.half_src(inst, 1)?);
                    if ty == "i16" {
                        let k16 = self.s.m.i32(16);
                        for x in [&mut a, &mut b] {
                            let t = self.s.m.bin(c, Bin::Shl, *x, k16);
                            *x = self.s.m.bin(c, Bin::AShr, t, k16);
                        }
                    }
                    (a, b)
                } else {
                    (self.src(inst, 0)?, self.src(inst, 1)?)
                };
                let signed = ty == "i32" || ty == "i16";
                let p = match op {
                    "eq" => pred::EQ,
                    "ne" | "lg" => pred::NE,
                    "lt" if signed => pred::SLT,
                    "le" if signed => pred::SLE,
                    "gt" if signed => pred::SGT,
                    "ge" if signed => pred::SGE,
                    "lt" => pred::IULT,
                    "le" => pred::IULE,
                    "gt" => pred::IUGT,
                    "ge" => pred::IUGE,
                    "f" | "t" => {
                        self.lane(inst, Some(op == "t"));
                        return Ok(());
                    }
                    _ => return Err("an integer compare"),
                };
                self.s.m.cmp(c, p, a, b)
            }
            _ => return Err(inst.name()),
        };
        self.lane_bits_for(inst, r);
        Ok(())
    }

    fn lane(&mut self, inst: &Inst, value: Option<bool>) {
        let b = self.s.m.bool(value == Some(true));
        self.lane_bits_for(inst, b);
    }

    fn lane_bits_for(&mut self, inst: &Inst, r: V) {
        let Fields::Valu(v) = &inst.fields else {
            return;
        };
        let code = if inst.name().starts_with("v_cmpx") {
            Some(EXEC)
        } else {
            match v.dst {
                Some(Operand::Scalar { code, .. }) => Some(code),
                _ => None,
            }
        };
        if let Some(lo) = code.and_then(|c| inst.write(Reg::S(c))) {
            self.lane_bits.insert(lo, r);
        }
        for &(_, w) in &inst.writes {
            self.vals
                .entry(w)
                .or_insert(Val::Missing("a lane mask read as data"));
        }
    }

    fn interp(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        let Some(&interp) = self.interps.get(&site) else {
            // The first half of a pair: its second half interpolates the
            // attribute itself, so nothing needs this half's partial sum.
            // But an f16 second half that writes the high half of the
            // register this one wrote keeps the low half as it was (the
            // console compiler reuses the register; the low half is not
            // read), so the register needs a value: 0.
            let name = inst.name();
            if name == "v_interp_p1_f32" || name == "v_interp_p1ll_f16" {
                let dst = match &inst.fields {
                    Fields::Vintrp { dst, .. } => Some(*dst),
                    Fields::Valu(v) => v.dst,
                    _ => None,
                };
                if let Some(Operand::Vector { reg, .. }) = dst {
                    let zero = self.s.m.i32(0);
                    self.write(inst, Reg::V(reg), zero, None);
                    return Ok(());
                }
            }
            return Err(FIRST_HALF);
        };
        let name = inst.name();
        let (dst, src) = match &inst.fields {
            Fields::Vintrp { dst, src, .. } => (*dst, Some(*src)),
            Fields::Valu(v) => {
                if v.abs != 0 || v.neg != 0 {
                    return Err("interpolation operand modifiers");
                }
                (v.dst.ok_or("an interpolation")?, v.src.get(1).copied())
            }
            _ => unreachable!(),
        };
        let Operand::Vector { reg, .. } = dst else {
            return Err("an interpolation");
        };
        // A float operand of the instruction.
        let float = |l: &mut Self, op: Option<Operand>| -> Result<V, Why> {
            let x = l.operand(inst, &op.ok_or("an interpolation operand")?)?;
            Ok(l.as_float(x))
        };
        // What the result adds to the evaluated channel (a second half's
        // first half, when the halves evaluate on their own).
        let mut add = None;
        let (attribute, eval) = match *interp {
            Interp::Interpolated {
                attribute,
                barycentric,
                ..
            } => {
                let mode = interp_mode(barycentric).ok_or("pull-model interpolation")?;
                let eval = if self.per_vertex(attribute.row) {
                    // The element is read per vertex elsewhere, so it is
                    // constant: weigh its vertices with SV_Barycentrics.
                    let mut ij = [None; 2];
                    for (index, w) in ij.iter_mut().enumerate() {
                        let x = match self.barycentric(barycentric, index as u8) {
                            Val::I32(x) => x,
                            Val::Missing(w) => return Err(w),
                            Val::Bit(_) => unreachable!(),
                        };
                        *w = Some(self.as_float(x));
                    }
                    Eval::Weights {
                        p0: true,
                        i: ij[0],
                        j: ij[1],
                    }
                } else {
                    Eval::Mode(mode)
                };
                (attribute, eval)
            }
            // P0, the provoking vertex: a flat (nointerpolation) input.
            Interp::Vertex {
                attribute,
                vertex: 2,
            } => (attribute, Eval::Mode(1)),
            // P10 and P20: what the first and second halves weigh, P1 - P0
            // and P2 - P0, which is what the hardware holds for an
            // attribute the program also interpolates.
            Interp::Vertex { attribute, vertex } if self.interpolated(attribute.row) => {
                let one = Some(self.s.m.f32(1f32.to_bits()));
                let (i, j) = if vertex == 0 {
                    (one, None)
                } else {
                    (None, one)
                };
                (attribute, Eval::Weights { p0: false, i, j })
            }
            Interp::Vertex { .. } => return Err("a non-provoking vertex value"),
            // A half of an interpolation with computed i or j: P0 + i P10,
            // or the old dst (f16: the third operand) + j P20.
            Interp::Weighted { attribute } if name.starts_with("v_interp_p1") => {
                let i = Some(float(self, src)?);
                (
                    attribute,
                    Eval::Weights {
                        p0: true,
                        i,
                        j: None,
                    },
                )
            }
            Interp::Weighted { attribute } => {
                let old = match &inst.fields {
                    Fields::Valu(v) => v.src.get(2).copied(),
                    _ => Some(dst),
                };
                add = Some(float(self, old)?);
                let j = Some(float(self, src)?);
                (
                    attribute,
                    Eval::Weights {
                        p0: false,
                        i: None,
                        j,
                    },
                )
            }
        };
        let packing = match &self.x.native.io {
            StageIo::Ps { inputs, .. } => inputs
                .iter()
                .find(|i| i.row == attribute.row && i.fp16)
                .map(|i| {
                    let packs = if i.pack2 {
                        input_packs(&self.x.native.io, &self.s.inputs)
                    } else {
                        Vec::new()
                    };
                    (i.pack2, packs)
                }),
            _ => None,
        };
        let f16 = name.ends_with("_f16");
        // The evaluated channel plus `add`, as a float.
        let total = |l: &mut Self, row: u8, ch: u8| -> Result<V, Why> {
            let x = l.eval_channel(row, ch, eval)?;
            let x = l.as_float(x);
            Ok(match add {
                Some(a) => l.s.m.bin(l.cur, Bin::Add, a, x),
                None => x,
            })
        };
        let x = match packing {
            None if f16 || attribute.high => return Err("a 16-bit read of a 32-bit input"),
            None => {
                let x = total(self, attribute.row, attribute.channel)?;
                self.as_int(x)
            }
            Some((pack2, packs)) => {
                // 16-bit values: one in the low half of each dword, or two
                // per dword (`packed_half`); the host's are 32-bit floats.
                let half = |l: &mut Self, h: u8| -> Result<Option<V>, Why> {
                    let src = if pack2 {
                        packed_half(&l.s.inputs, &packs, attribute.row, h)
                    } else {
                        h.is_multiple_of(2).then_some((attribute.row, h / 2))
                    };
                    match src {
                        Some((row, ch)) => total(l, row, ch).map(Some),
                        None => Ok(None),
                    }
                };
                let to_f16 = |l: &mut Self, f: V| {
                    let i32t = l.s.t.i32;
                    l.s.op(l.cur, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
                };
                let h = 2 * attribute.channel + u8::from(attribute.high);
                let c = self.cur;
                if name == "v_interp_p1ll_f16" {
                    // An f32 result from 16-bit vertex values.
                    let f = half(self, h)?.ok_or("a packed input half no element holds")?;
                    self.as_int(f)
                } else if f16 {
                    let mut f = half(self, h)?.ok_or("a packed input half no element holds")?;
                    if let Fields::Valu(v) = &inst.fields {
                        // omod, then clamp, before the one rounding to 16 bits; op_sel[3]
                        // picks the destination half (VIctory e29391f: the low half was
                        // always written, the high one's value never arrived).
                        let (omod, clamp) = (v.omod, v.clamp);
                        if omod != 0 {
                            let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(omod)];
                            let k = self.s.m.f32(factor.to_bits());
                            f = self.s.m.bin(c, Bin::Mul, f, k);
                        }
                        if clamp {
                            f = self.unary(7, f);
                        }
                        let lo = to_f16(self, f);
                        return self.write_half(inst, lo, None);
                    }
                    let lo = to_f16(self, f);
                    self.low_half(inst, reg, lo)
                } else if matches!(eval, Eval::Mode(1)) {
                    // The whole dword of a flat input: both halves.
                    let h = 2 * attribute.channel;
                    let z = self.s.m.i32(0);
                    let lo = match half(self, h)? {
                        Some(f) => to_f16(self, f),
                        None => z,
                    };
                    let hi = match half(self, h + 1)? {
                        Some(f) => to_f16(self, f),
                        None => z,
                    };
                    let k16 = self.s.m.i32(16);
                    let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                    self.s.m.bin(c, Bin::Or, lo, hi)
                } else {
                    return Err("32-bit interpolation of a 16-bit input");
                }
            }
        };
        // A pixel interpolates in every lane; guards only hide inactive ones.
        self.write(inst, Reg::V(reg), x, None);
        Ok(())
    }

    /// Whether the program reads attribute row `row` per vertex (an
    /// interpolation with computed barycentrics, P10 or P20 of a row it also
    /// interpolates, or P0 of an element it also interpolates): then its
    /// element is declared constant and read with `attributeAtVertex`, and
    /// its interpolations weigh the vertices with `SV_Barycentrics`.
    ///
    /// P0 with an interpolation of the same element (P.4: 0x1c8 pixel
    /// programs read some channels of an attribute as the provoking vertex
    /// and interpolate the others; a host element has one interpolation
    /// mode, so these were refused as "one input interpolated two ways"):
    /// P0 is the provoking vertex's value, which a constant element's
    /// `loadInput` gives with every bit kept, and the interpolation is P0 +
    /// i (P1 - P0) + j (P2 - P0) as the hardware evaluates it, the host's
    /// weights of vertices 1 and 2 for i and j. Vertex 0 of
    /// `attributeAtVertex` and weight x of `SV_Barycentrics` are the
    /// provoking vertex (the SV_Barycentrics specification, "Barycentric
    /// Coordinate Ordering"), and the sum over vertices 1 and 2 does not
    /// depend on their order. Taken per element, not per row, so that a
    /// program that translated before (P0 of one element, another element
    /// of the row interpolated) translates as it did.
    fn per_vertex(&self, row: u8) -> bool {
        self.x.io.interps.iter().any(|(_, i)| match *i {
            Interp::Weighted { attribute } => attribute.row == row,
            Interp::Vertex {
                attribute,
                vertex: 2,
            } => attribute.row == row && self.interpolated_with(row, attribute.channel),
            Interp::Vertex { attribute, .. } => attribute.row == row && self.interpolated(row),
            Interp::Interpolated { .. } => false,
        })
    }

    /// Whether the program interpolates a channel of row `row` that the
    /// signature holds in the same element as channel `ch`.
    fn interpolated_with(&self, row: u8, ch: u8) -> bool {
        let Some((id, _)) = self.find_input(row, ch) else {
            return false;
        };
        self.x.io.interps.iter().any(|(_, i)| match *i {
            Interp::Interpolated { attribute, .. } | Interp::Weighted { attribute } => {
                attribute.row == row
                    && self
                        .find_input(row, attribute.channel)
                        .is_some_and(|(j, _)| j == id)
            }
            Interp::Vertex { .. } => false,
        })
    }

    /// Whether the program interpolates attribute row `row` (so the
    /// hardware holds P1 - P0 and P2 - P0 for it).
    fn interpolated(&self, row: u8) -> bool {
        self.x.io.interps.iter().any(|(_, i)| match *i {
            Interp::Interpolated { attribute, .. } | Interp::Weighted { attribute } => {
                attribute.row == row
            }
            Interp::Vertex { .. } => false,
        })
    }

    /// Channel `ch` of input row `row` evaluated as `eval` says, as raw bits.
    fn eval_channel(&mut self, row: u8, ch: u8, eval: Eval) -> Result<V, Why> {
        let (id, col) = self
            .find_input(row, ch)
            .ok_or("an input the signature lacks")?;
        let mode = match eval {
            Eval::Mode(mode) => mode,
            Eval::Weights { .. } => 1,
        };
        let e = &mut self.s.inputs[id];
        if e.interp != mode && e.usage != 0 {
            return Err("one input interpolated two ways");
        }
        e.interp = mode;
        let Eval::Weights { p0, i, j } = eval else {
            return match self.load_any_input(id, col) {
                Val::I32(x) => Ok(x),
                _ => Err("an input"),
            };
        };
        let v0 = self.vertex_input(id, col, 0);
        let c = self.cur;
        let mut acc = p0.then_some(v0);
        for (k, w) in [(1, i), (2, j)] {
            let Some(w) = w else { continue };
            let vk = self.vertex_input(id, col, k);
            let d = self.s.m.bin(c, Bin::Sub, vk, v0);
            acc = Some(match acc {
                Some(a) => self.fmad(w, d, a),
                None => self.s.m.bin(c, Bin::Mul, w, d),
            });
        }
        let acc = acc.ok_or("an interpolation")?;
        Ok(self.as_int(acc))
    }

    /// Vertex `k` (0 the provoking vertex, as `barycentric` orders them)
    /// of a constant input element's channel, as a float.
    fn vertex_input(&mut self, id: usize, col: u8, k: u8) -> V {
        let e = &mut self.s.inputs[id];
        e.usage |= 1 << col;
        let int = e.comp != 9;
        let (ty, suffix) = if int {
            (self.s.t.i32, ".i32")
        } else {
            (self.s.t.f32, ".f32")
        };
        self.s.flags |= flags::BARYCENTRICS;
        let entry = self.s.entry;
        let args = [
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col),
            self.s.m.i8(k),
        ];
        let v = self.s.op(
            entry,
            &format!("attributeAtVertex{suffix}"),
            Attr::ReadNone,
            ty,
            137,
            &args,
        );
        if int {
            self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.f32)
        } else {
            v
        }
    }

    /// `x` (an f16 in the low bits) as the low half of VGPR `reg`: 16-bit
    /// results keep the register's high half (GFX10).
    fn low_half(&mut self, inst: &Inst, reg: u8, x: V) -> V {
        let c = self.cur;
        let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
            Some(Ok(o)) => o,
            _ => self.s.m.i32(0),
        };
        let (high, low) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF));
        let old = self.s.m.bin(c, Bin::And, old, high);
        let x = self.s.m.bin(c, Bin::And, x, low);
        self.s.m.bin(c, Bin::Or, old, x)
    }

    fn image(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Image {
            data,
            addr,
            dmask,
            dim,
            unorm,
            a16,
            d16,
            tfe,
            lwe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        if *tfe || *lwe {
            return Err("an image access with tfe or lwe");
        }
        let name = inst.name();
        // A load or sample with no channel enabled returns the first.
        let dmask = if *dmask == 0 { &1 } else { dmask };
        let site = (b, i);
        let guard = self.memory_guard(b, i)?;
        let c = self.cur;
        let (kind, coords) = match dim {
            0 => (1, 1),
            1 => (2, 2),
            2 => (4, 3),
            // Sampled (face coordinates and face, see `cube_direction`) or
            // sized only.
            3 if name.starts_with("image_sample")
                || name.starts_with("image_gather")
                || name == "image_get_resinfo" =>
            {
                (5, 3)
            }
            4 => (6, 2),
            5 => (7, 3),
            _ => return Err("an image dimension (cube loads or MSAA)"),
        };
        // Address VGPRs in order.
        let mut regs = Vec::new();
        for a in addr {
            if let Operand::Vector { reg, dwords } = *a {
                regs.extend((0..dwords).map(|k| reg + k));
            }
        }
        // Full 32-bit address VGPR at `reg_idx` (offset, bias, z-compare).
        let addr_u32 = |l: &mut Self, reg_idx: usize| -> Result<V, Why> {
            let r = *regs.get(reg_idx).ok_or("an image address")?;
            let v = inst.read(Reg::V(r)).ok_or("an image address")?;
            l.i32_of(v)
        };
        // With a16, two 16-bit components per VGPR starting at `base_reg`, low half first.
        let addr_packed = |l: &mut Self, base_reg: usize, k: usize| -> Result<V, Why> {
            let x = addr_u32(l, base_reg + if *a16 { k / 2 } else { k })?;
            if !*a16 {
                return Ok(x);
            }
            let c = l.cur;
            let (sh, mask) = (l.s.m.i32(16 * (k as u32 % 2)), l.s.m.i32(0xFFFF));
            let x = l.s.m.bin(c, Bin::LShr, x, sh);
            Ok(l.s.m.bin(c, Bin::And, x, mask))
        };
        let addr_val = |l: &mut Self, k: usize| -> Result<V, Why> { addr_packed(l, 0, k) };
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked image")?;
        let store = name.starts_with("image_store");
        let uav = store
            || self
                .used_kind(src)
                .is_some_and(|u| u.kind == ResourceType::Uav);
        // A UAV inside an ordered section is a rasterizer ordered view.
        let ordered = uav && self.ordered.contains(&site);
        if ordered {
            self.s.flags |= flags::ROVS;
        }
        let rov = if ordered { 0x2000 } else { 0 };
        let props = (kind | if uav { 0x1000 } else { 0 } | rov, 0x409);
        if let Some(op) = name.strip_prefix("image_atomic_") {
            // GLC returns the old value. DXIL implements subtraction by adding
            // the two's complement of the operand at the same width.
            let code = match op {
                "add" | "sub" => 0,
                "and" => 1,
                "or" => 2,
                "xor" => 3,
                "smin" => 4,
                "smax" => 5,
                "umin" => 6,
                "umax" => 7,
                "swap" => 8,
                "cmpswap" => u32::MAX,
                _ => return Err(name),
            };
            let Fields::Image { cache, .. } = &inst.fields else {
                unreachable!()
            };
            // 16-bit coordinates (a16) are read as `addr_val` reads them.
            if *d16 {
                return Err("a 16-bit image atomic");
            }
            // Compare-exchange consumes a replacement followed by a comparand.
            let compare = code == u32::MAX;
            let wide = match (compare, *dmask) {
                (false, 1) | (true, 3) => false,
                (false, 3) | (true, 15) => true,
                _ => return Err("an image atomic data mask"),
            };
            let iu = self.s.m.undef(self.s.t.i32);
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let Operand::Vector { reg, .. } = *data else {
                return Err("image atomic data");
            };
            let width = if wide { 2 } else { 1 };
            let vals = self.vgprs(inst, data, if compare { 2 * width } else { width })?;
            let (ty, component) = if wide {
                self.s.flags |= flags::INT64 | flags::ATOMIC_TYPED64 | flags::ATOMIC_HEAP64;
                (self.s.m.int(64), 0x107) // one uint64_t in an R32G32_UINT view
            } else {
                (self.s.t.i32, 0x105)
            };
            let original = if wide {
                self.join64(vals[0], vals[1])
            } else {
                vals[0]
            };
            let value = if op == "sub" {
                let zero = self.s.m.int_const(ty, 0);
                self.s.m.bin(c, Bin::Sub, zero, original)
            } else {
                original
            };
            let h = self.handle(site, src, false, (kind | 0x1000 | rov, component))?;
            let mut args = vec![h];
            let (intrinsic, opcode) = if compare {
                let comparand = if wide {
                    self.join64(vals[2], vals[3])
                } else {
                    vals[1]
                };
                args.extend(cs);
                args.extend([comparand, value]);
                let intrinsic = if wide {
                    "atomicCompareExchange.i64"
                } else {
                    "atomicCompareExchange.i32"
                };
                (intrinsic, 79)
            } else {
                args.push(self.s.m.i32(code));
                args.extend(cs);
                args.push(value);
                (
                    if wide {
                        "atomicBinOp.i64"
                    } else {
                        "atomicBinOp.i32"
                    },
                    78,
                )
            };
            let at = self.begin_guarded(guard);
            let r = self
                .s
                .op(self.cur, intrinsic, Attr::NoUnwind, ty, opcode, &args);
            if cache.glc {
                let old = self.end_guarded(at, &[(r, original)])[0];
                if wide {
                    let (lo, hi) = self.split64(old);
                    self.write(inst, Reg::V(reg), lo, None);
                    self.write(inst, Reg::V(reg + 1), hi, None);
                } else {
                    self.write(inst, Reg::V(reg), old, None);
                }
            } else {
                self.end_guarded(at, &[]);
            }
            return Ok(());
        }
        if store {
            if name != "image_store" {
                return Err("an image store to a mip level");
            }
            // shortcut: stores are taken to write all four channels of a
            // float format (the console converts by the view's format).
            // One channel goes into a view the program also counts in.
            let counter = *dmask == 1 && self.is_counter(src);
            // The first one, two or three channels (R, RG, RGB): the data
            // holds those, packed; a view of a format with that many has no
            // others to keep (the title's own compute programs, P.4, write
            // single-channel targets so). Other masks could leave channels
            // the format has: refused.
            let prefix = matches!(*dmask, 1 | 3 | 7) && !counter;
            // Other masks (553 of 566 P.4 programs: alpha alone, `0x8`, to
            // mark texels a pass did not light): the texel is read, the
            // channels the mask names replaced, all four written back.
            // shortcut: right where each texel has one writing thread in the
            // dispatch, as in those programs (each thread takes one entry of
            // a list of texels); two threads writing different channels of
            // one texel at once could lose one's write.
            // `VICTORY_PARTIAL_IMAGE_STORES=0` refuses them, as before.
            let merge = *dmask != 0xF && !counter && !prefix;
            if merge && crate::envs::var_os("VICTORY_WHY_MERGE").is_some() {
                eprintln!(
                    "WHY-MERGE image store of mask {dmask:#x} merged with a read of the texel at {:#x}",
                    inst.machine.offset
                );
            }
            if merge && crate::envs::var_os("VICTORY_PARTIAL_IMAGE_STORES").is_some_and(|v| v == "0") {
                return Err("an image store of some channels");
            }
            let iu = self.s.m.undef(self.s.t.i32);
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let Operand::Vector { reg, .. } = *data else {
                return Err("image store data");
            };
            if counter {
                let v = inst.read(Reg::V(reg)).ok_or("image store data")?;
                let x = self.i32_of(v)?;
                // A 16-bit integer, extended by the view's sign: the same
                // number either way only if it is known to be small.
                if *d16 && !self.s.m.int_k(x).is_some_and(|(_, k)| k < 0x8000) {
                    return Err("a 16-bit image store of one channel");
                }
                let h = self.handle(site, src, false, (kind | 0x1000 | rov, 0x105))?;
                let at = self.begin_guarded(guard);
                // All four channels are written (the validator wants them
                // all): the view has the first alone.
                let mut args = vec![h];
                args.extend(cs);
                args.extend([x; 4]);
                args.push(self.s.m.i8(0xF));
                let void = self.s.t.void;
                self.s.op(
                    self.cur,
                    "textureStore.i32",
                    Attr::NoUnwind,
                    void,
                    67,
                    &args,
                );
                self.end_guarded(at, &[]);
                return Ok(());
            }
            let h = self.handle(site, src, false, props)?;
            let at = self.begin_guarded(guard);
            // The texel as it is, for the channels a merged store keeps.
            let kept = if merge {
                self.s.flags |= flags::TYPED_UAV_LOADS;
                let mut args = vec![h, iu];
                args.extend(&cs);
                args.extend([iu; 3]);
                let rr = self.s.t.res_ret;
                Some(
                    self.s
                        .op(self.cur, "textureLoad.f32", Attr::ReadOnly, rr, 66, &args),
                )
            } else {
                None
            };
            let mut vals = Vec::new();
            let present = (*dmask as u32).count_ones() as u8;
            for c in 0..4u8 {
                // The data register of channel `c`: the channels the mask
                // names, packed in order.
                let k = if merge {
                    if *dmask & (1 << c) == 0 {
                        let r = kept.expect("loaded");
                        vals.push(self.s.m.extract(self.cur, r, u32::from(c)));
                        continue;
                    }
                    (*dmask & ((1u8 << c) - 1)).count_ones() as u8
                } else {
                    c
                };
                if k >= present {
                    // A channel the store does not write (a prefix mask).
                    vals.push(self.s.m.f32(0));
                    continue;
                }
                // d16: two f16 channels per VGPR, low half first.
                let r = if *d16 { k / 2 } else { k };
                let v = inst.read(Reg::V(reg + r)).ok_or("image store data")?;
                vals.push(if *d16 {
                    let mut x = self.i32_of(v)?;
                    if k % 2 == 1 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(self.cur, Bin::LShr, x, k16);
                    }
                    let f32t = self.s.t.f32;
                    self.s
                        .op(self.cur, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x])
                } else {
                    self.float_of(v)?
                });
            }
            let vals: Vec<V> = vals.into_iter().map(|v| self.nan_guard(v, false)).collect();
            let mut args = vec![h];
            args.extend(cs);
            args.extend(vals);
            args.push(self.s.m.i8(0xF));
            let void = self.s.t.void;
            self.s.op(
                self.cur,
                "textureStore.f32",
                Attr::NoUnwind,
                void,
                67,
                &args,
            );
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let has_cl = name.ends_with("_cl");
        let (op, sample) = match name {
            "image_sample" | "image_sample_o" | "image_sample_cl" => (60, true),
            "image_sample_lz" | "image_sample_l" | "image_sample_lz_o" => (62, true),
            "image_sample_b" | "image_sample_b_cl" => (61, true),
            "image_sample_c_lz" => (65, true),
            "image_sample_d" | "image_sample_d_cl" => (63, true),
            "image_get_lod" if self.s.pixel => (81, true),
            // Implicit derivatives: pixel shaders only.
            "image_sample_c" if self.s.pixel => (64, true),
            "image_sample_c_cl" if self.s.pixel => (64, true),
            "image_gather4" | "image_gather4_lz" | "image_gather4_lz_o" | "image_gather4_l"
            | "image_gather4_l_o" => (73, true),
            "image_load" | "image_load_mip" => (66, false),
            "image_get_resinfo" => (72, false),
            _ => return Err(name),
        };
        if op == 72 {
            // Width, height, depth or layers, levels (per dmask) of the level
            // in the first address: DXIL's dimensions; a channel DXIL leaves
            // out reads 1 (UAVs: one level).
            let h = self.handle(site, src, false, props)?;
            let mip = if uav {
                self.s.m.undef(self.s.t.i32)
            } else {
                addr_val(self, 0)?
            };
            let i32t = self.s.t.i32;
            let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
            let d = self
                .s
                .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
            let one = self.s.m.i32(1);
            let present = match kind {
                1 => [true, false, false, true],
                2 | 5 | 6 => [true, true, false, true],
                _ => [true, true, true, true],
            };
            let Operand::Vector { reg, .. } = *data else {
                return Err("an image result");
            };
            for (k, ch) in (0..4u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
                let x = if ch == 3 && uav || !present[ch as usize] {
                    one
                } else {
                    self.s.m.extract(c, d, ch)
                };
                self.write(inst, Reg::V(reg + k as u8), x, guard);
            }
            return Ok(());
        }
        if uav && op != 66 {
            return Err("sampling a UAV");
        }
        let h = self.handle(site, src, false, props)?;
        let fu = self.s.m.undef(self.s.t.f32);
        let iu = self.s.m.undef(self.s.t.i32);
        // A gather at a named level, done as four texel reads (below).
        let mut gathered: Option<[V; 4]> = None;
        let r = if sample {
            let ss = self
                .descriptors
                .get(&(site, true))
                .copied()
                .ok_or("an untracked sampler")?;
            // Comparison: the reference value is the first address after
            // the bias, and the sampler is a comparison sampler.
            let cmp = matches!(op, 64 | 65);
            if cmp && (*a16 || dmask.count_ones() != 1) {
                return Err("a comparison sample of 16-bit coordinates or several channels");
            }
            let mut sampler_choice: Option<(V, Vec<u32>)> = None;
            let sh = match ss {
                Source::Phi { block, args } => {
                    match self.sampler_phi_choice(*block, args, cmp, 8) {
                        Ok((None, regs)) => self.s.sampler_handle(self.cur, regs[0]),
                        Ok((Some(idx), regs)) => {
                            let first = self.s.sampler_handle(self.cur, regs[0]);
                            sampler_choice = Some((idx, regs));
                            first
                        }
                        Err(_) => {
                            self.handle(site, ss, true, (14 | if cmp { 0x8000 } else { 0 }, 0))?
                        }
                    }
                }
                _ => self.handle(site, ss, true, (14 | if cmp { 0x8000 } else { 0 }, 0))?,
            };
            // Texel offsets (`_o`) come first: x in bits 0-5, y in 8-13,
            // signed (programmable offsets: gathers only).
            let offset_word = name.ends_with("_o");
            let first = usize::from(offset_word)
                + usize::from(name.starts_with("image_sample_b"))
                + usize::from(cmp);
            // Coordinates the size divides (not the array slice); explicit
            // gradients (x then y) come before the coordinates.
            let spatial = coords - usize::from(kind == 6 || kind == 7);
            // A cube's gradients are the two of its face coordinates.
            let grads = if kind == 5 { 2 } else { spatial };
            let deriv_regs = if op == 63 {
                if *a16 { grads.div_ceil(2) } else { grads }
            } else {
                0
            };
            let coord_base = first + 2 * deriv_regs;
            let mut cs = vec![fu; 4];
            // With a16, sampling coordinates, gradients, LOD and clamp are f16.
            let to_float = |l: &mut Self, x: V| {
                if *a16 {
                    let f = l.s.t.f32;
                    l.s.op(l.cur, "legacyF16ToF32", Attr::ReadNone, f, 131, &[x])
                } else {
                    l.as_float(x)
                }
            };
            if kind == 5 && (*unorm || op == 81) {
                return Err("a cube sample with texel coordinates or a level query");
            }
            // A level query takes no array slice (the code may pass anything
            // there, e.g. an unwritten register; DXIL wants it undefined).
            let read = if op == 81 { spatial } else { coords };
            for (k, slot) in cs.iter_mut().enumerate().take(read) {
                let x = addr_packed(self, coord_base, k)?;
                *slot = to_float(self, x);
            }
            if kind == 5 {
                let dir = self.cube_direction(cs[0], cs[1], cs[2]);
                cs[..3].copy_from_slice(&dir);
            }
            if *unorm {
                // Texel coordinates: divided by the size of level 0.
                let i32t = self.s.t.i32;
                let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                let z = self.s.m.i32(0);
                let d = self
                    .s
                    .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
                for (k, slot) in cs.iter_mut().enumerate().take(spatial) {
                    let n = self.s.m.extract(c, d, k as u32);
                    let n = self.s.m.cast(c, Cast::UiToFp, n, self.s.t.f32);
                    *slot = self.s.m.bin(c, Bin::SDiv, *slot, n);
                }
            }
            if op == 81 {
                // The clamped then the unclamped level of detail. An array's
                // slice is not part of the coordinates here: the host's
                // `calculateLOD` wants it undef (a 2D array's third
                // coordinate, a 1D array's second and third).
                let (x0, x1, x2) = match kind {
                    6 => (cs[0], fu, fu),
                    7 => (cs[0], cs[1], fu),
                    _ => (cs[0], cs[1], cs[2]),
                };
                let Operand::Vector { reg, .. } = *data else {
                    return Err("an image result");
                };
                let f32t = self.s.t.f32;
                for (k, ch) in (0..2u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
                    let clamped = self.s.m.bool(ch == 0);
                    let lod = self.s.op(
                        c,
                        "calculateLOD.f32",
                        Attr::ReadOnly,
                        f32t,
                        81,
                        &[h, sh, x0, x1, x2, clamped],
                    );
                    let x = self.as_int(lod);
                    self.write(inst, Reg::V(reg + k as u8), x, guard);
                }
                return Ok(());
            }
            let offsets = if kind == 5 {
                0
            } else {
                (coords - usize::from(kind == 6 || kind == 7)).min(3)
            };
            let zero = self.s.m.i32(0);
            let mut os = vec![iu; 3];
            for o in os.iter_mut().take(offsets) {
                *o = zero;
            }
            if offset_word && offsets > 0 {
                // The offset word is always 32-bit (6-bit signed X/Y/Z in bits
                // 0..5, 8..13, 16..21), even under `a16`. DXIL `sample*` ops
                // require immediate constant offsets in -8..=7; fold constant
                // words in range directly, and keep dynamic extraction for
                // programmable gathers / out-of-range offsets.
                let w = addr_u32(self, 0)?;
                let folded = self.s.m.int_value(w).and_then(|w| {
                    let w = w as u32;
                    let fields: Vec<i32> = (0..offsets)
                        .map(|k| {
                            let x = (w >> (8 * k) & 0x3F) as i32;
                            if x >= 32 { x - 64 } else { x }
                        })
                        .collect();
                    fields
                        .iter()
                        .all(|&f| (-8..=7).contains(&f))
                        .then_some(fields)
                });
                if let Some(fields) = folded {
                    for (o, f) in os.iter_mut().zip(fields) {
                        *o = self.s.m.i32(f as u32);
                    }
                } else {
                    for (k, at) in [(0, 26), (1, 18), (2, 10)].into_iter().take(offsets) {
                        // Bits at..at+5 sign-extended: shift up, then down.
                        let left = self.s.m.i32(at);
                        let t = self.s.m.bin(c, Bin::Shl, w, left);
                        let k26 = self.s.m.i32(26);
                        os[k] = self.s.m.bin(c, Bin::AShr, t, k26);
                    }
                }
            }
            let mut args = vec![h, sh];
            args.extend(&cs);
            let clamp = if has_cl {
                let x = addr_packed(self, coord_base, coords)?;
                to_float(self, x)
            } else {
                fu
            };
            let call_sample = |l: &mut Self,
                               intrinsic: &str,
                               opcode: u32,
                               args: &[V],
                               gathered: &mut Option<[V; 4]>|
             -> V {
                let Some((idx, ref regs)) = sampler_choice else {
                    return l
                        .s
                        .op(c, intrinsic, Attr::ReadOnly, l.s.t.res_ret, opcode, args);
                };
                let merge = l.s.m.new_block();
                let mut cur_test = c;
                let mut per_ch: [Vec<(V, usize)>; 4] = Default::default();
                let mut last_r = args[0];
                for (i, &reg) in regs.iter().enumerate() {
                    let arm = if i + 1 == regs.len() {
                        cur_test
                    } else {
                        let arm = l.s.m.new_block();
                        let next = l.s.m.new_block();
                        let k = l.s.m.i32(i as u32);
                        let cond = l.s.m.cmp(cur_test, pred::EQ, idx, k);
                        l.s.m.terminate(cur_test, Term::CondBr(cond, arm, next));
                        cur_test = next;
                        arm
                    };
                    let mut arm_args = args.to_vec();
                    arm_args[1] = l.s.sampler_handle(arm, reg);
                    let r_i = l.s.op(
                        arm,
                        intrinsic,
                        Attr::ReadOnly,
                        l.s.t.res_ret,
                        opcode,
                        &arm_args,
                    );
                    for (ch, slot) in per_ch.iter_mut().enumerate() {
                        let v = l.s.m.extract(arm, r_i, ch as u32);
                        slot.push((v, arm));
                    }
                    l.s.m.terminate(arm, Term::Br(merge));
                    last_r = r_i;
                }
                let mut phis = [fu; 4];
                for (ch, incoming) in per_ch.into_iter().enumerate() {
                    let phi = l.s.m.phi(merge, l.s.t.f32);
                    l.s.m.set_phi(phi, incoming);
                    phis[ch] = phi;
                }
                *gathered = Some(phis);
                l.cur = merge;
                last_r
            };
            match op {
                // Outside a pixel shader there are no screen derivatives:
                // the validator refuses `sample` there ("features
                // incompatible with the shader stage": 730 compute programs,
                // among them the G-buffer resolves and the sky), and what a
                // driver does with it is its own affair.
                // shortcut: such a sample reads level 0 (a bias: that
                // level). The console takes derivatives from neighbouring
                // lanes there; compute them from the lanes if a resolve
                // shows the wrong mip.
                60 if !self.s.pixel => {
                    args.extend(&os);
                    args.push(self.s.m.f32(0));
                    call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                }
                60 => {
                    args.extend(&os);
                    args.push(clamp);
                    call_sample(self, "sample.f32", 60, &args, &mut gathered)
                }
                61 => {
                    // With a16 the bias is an f16 in the low half of its
                    // word (the word is whole, the value is not).
                    let bias = addr_u32(self, usize::from(offset_word))?;
                    let bias = if *a16 {
                        let low = self.s.m.i32(0xFFFF);
                        let bias = self.s.m.bin(c, Bin::And, bias, low);
                        to_float(self, bias)
                    } else {
                        self.as_float(bias)
                    };
                    args.extend(&os);
                    if self.s.pixel {
                        args.extend([bias, clamp]);
                        call_sample(self, "sampleBias.f32", 61, &args, &mut gathered)
                    } else {
                        // As above: the bias is the level.
                        args.push(bias);
                        call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                    }
                }
                63 if kind == 5 => {
                    // A cube with explicit gradients: the host wants them
                    // as changes of the direction, the console gives the
                    // changes of the face coordinates (the face is one
                    // unit wide). The level they select is taken from the
                    // longer of the two, in texels, and sampled directly.
                    // shortcut: no anisotropic filtering for these samples
                    // (the longer axis alone decides the level).
                    let mut len = [fu; 2];
                    for (axis, slot) in len.iter_mut().enumerate() {
                        let mut sum = self.s.m.f32(0);
                        for k in 0..2 {
                            let x = addr_packed(self, first + axis * deriv_regs, k)?;
                            let x = to_float(self, x);
                            let sq = self.s.m.bin(c, Bin::Mul, x, x);
                            sum = self.s.m.bin(c, Bin::Add, sum, sq);
                        }
                        *slot = self.unary(24, sum); // square root
                    }
                    let longer = self.binary(35, len[0], len[1]); // maximum
                    let i32t = self.s.t.i32;
                    let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                    let z = self.s.m.i32(0);
                    let d = self
                        .s
                        .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
                    let width = self.s.m.extract(c, d, 0);
                    let width = self.s.m.cast(c, Cast::UiToFp, width, self.s.t.f32);
                    let texels = self.s.m.bin(c, Bin::Mul, longer, width);
                    // DXIL's logarithm is the one to base 2 (it was taken for
                    // the natural one: every level came out 1.44 times too
                    // high; DexNom/VIctory 921d8d3b). A length of 0 gives
                    // minus infinity, which the sampler clamps to level 0.
                    // SampleLevel takes no clamp: the instruction's least
                    // level is applied here.
                    let lod = self.unary(23, texels);
                    let lod = if has_cl {
                        self.binary(35, lod, clamp)
                    } else {
                        lod
                    };
                    args.extend(&os);
                    args.push(lod);
                    call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                }
                63 => {
                    let mut g = vec![fu; 6];
                    for k in 0..spatial {
                        let x = addr_packed(self, first, k)?;
                        g[k] = to_float(self, x);
                        let y = addr_packed(self, first + deriv_regs, k)?;
                        g[3 + k] = to_float(self, y);
                    }
                    args.extend(&os);
                    args.extend(g);
                    args.push(clamp);
                    call_sample(self, "sampleGrad.f32", 63, &args, &mut gathered)
                }
                64 | 65 => {
                    let reference = addr_u32(self, first - 1)?;
                    let reference = self.as_float(reference);
                    args.extend(&os);
                    args.push(reference);
                    let name = if op == 64 {
                        args.push(clamp);
                        "sampleCmp.f32"
                    } else {
                        "sampleCmpLevelZero.f32"
                    };
                    call_sample(self, name, op, &args, &mut gathered)
                }
                62 => {
                    let lod = if name == "image_sample_l" {
                        let x = addr_packed(self, coord_base, coords)?;
                        to_float(self, x)
                    } else {
                        self.s.m.f32(0)
                    };
                    args.extend(&os);
                    args.push(lod);
                    call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                }
                _ => {
                    if name == "image_gather4" {
                        return Err("a gather with implicit level");
                    }
                    if dmask.count_ones() != 1 {
                        return Err("a gather of several channels");
                    }
                    if matches!(name, "image_gather4_l" | "image_gather4_l_o")
                        && coords == 2
                        && spatial == 2
                    {
                        // The host's gather has no level: it read level 0
                        // where the title names one (the depth pyramid its
                        // occlusion tests read: most of the world was
                        // culled against the wrong depths). The four texels
                        // are read at the level instead, in the gather's
                        // order: (u0,v1) (u1,v1) (u1,v0) (u0,v0).
                        // With an offset too (`image_gather4_l_o`): the
                        // offset is in texels of that level.
                        // The title's meshlet culling takes a 4x4 block of
                        // the pyramid as one gather and three offset ones
                        // ((2,0), (0,2), (2,2)); the three read level 0,
                        // two texels beside the first one's place, so a
                        // meshlet three or four texels wide was tested
                        // against a quarter of what it covers.
                        // shortcut: the level is rounded to a whole one and
                        // coordinates past the edge are clamped, whatever
                        // the sampler says.
                        let lod = addr_packed(self, coord_base, coords)?;
                        let lod = to_float(self, lod);
                        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
                        let zero = self.s.m.f32(0);
                        let lod = self.binary(35, lod, zero); // maximum
                        let lod = self.unary(26, lod); // round to nearest
                        let mip = self.s.m.cast(c, Cast::FpToUi, lod, i32t);
                        let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                        let d = self
                            .s
                            .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
                        let half = self.s.m.f32(0.5f32.to_bits());
                        let one = self.s.m.f32(1.0f32.to_bits());
                        let (mut lo, mut hi) = ([iu; 2], [iu; 2]);
                        for k in 0..2 {
                            let n = self.s.m.extract(c, d, k as u32);
                            let n = self.s.m.cast(c, Cast::UiToFp, n, f32t);
                            let last = self.s.m.bin(c, Bin::Sub, n, one);
                            let t = self.s.m.bin(c, Bin::Mul, cs[k], n);
                            let t = self.s.m.bin(c, Bin::Sub, t, half);
                            let first = self.unary(27, t); // round down
                            // The offset word's field (0 without one).
                            let by = self.s.m.cast(c, Cast::SiToFp, os[k], f32t);
                            let first = self.s.m.bin(c, Bin::Add, first, by);
                            let next = self.s.m.bin(c, Bin::Add, first, one);
                            for (slot, x) in [(&mut lo[k], first), (&mut hi[k], next)] {
                                let x = self.binary(35, x, zero); // maximum
                                let x = self.binary(36, x, last); // minimum
                                *slot = self.s.m.cast(c, Cast::FpToSi, x, i32t);
                            }
                        }
                        let ch = dmask.trailing_zeros();
                        let mut g = [fu; 4];
                        let mut read = None;
                        let texels = [
                            (lo[0], hi[1]),
                            (hi[0], hi[1]),
                            (hi[0], lo[1]),
                            (lo[0], lo[1]),
                        ];
                        for (slot, (x, y)) in g.iter_mut().zip(texels) {
                            let r = self.s.op(
                                c,
                                "textureLoad.f32",
                                Attr::ReadOnly,
                                self.s.t.res_ret,
                                66,
                                &[h, mip, x, y, iu, iu, iu, iu],
                            );
                            *slot = self.s.m.extract(c, r, ch);
                            read = Some(r);
                        }
                        // Experiment (P.4, the culling that hid the house):
                        // `VICTORY_GATHER_LEVEL_CONST=<f32>` makes every
                        // level gather read that value, so that an occlusion
                        // test against the depth pyramid can be ruled in or out.
                        if let Some(k) = crate::envs::var("VICTORY_GATHER_LEVEL_CONST")
                            .ok()
                            .and_then(|v| v.parse::<f32>().ok())
                        {
                            let k = self.s.m.f32(k.to_bits());
                            g = [k; 4];
                        }
                        gathered = Some(g);
                        read.expect("four reads")
                    } else {
                        args.extend(&os[..2]);
                        args.push(self.s.m.i32(dmask.trailing_zeros()));
                        call_sample(self, "textureGather.f32", 73, &args, &mut gathered)
                    }
                }
            }
        } else {
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let mip = if name == "image_load_mip" {
                addr_val(self, coords)?
            } else if uav {
                // Our declarations have four channels.
                self.s.flags |= flags::TYPED_UAV_LOADS;
                iu
            } else {
                self.s.m.i32(0)
            };
            let mut args = vec![h, mip];
            args.extend(&cs);
            args.extend([iu, iu, iu]);
            self.s.op(
                c,
                "textureLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                66,
                &args,
            )
        };
        let Operand::Vector { reg, .. } = *data else {
            return Err("an image result");
        };
        let channels: Vec<u32> = if op == 73 {
            vec![0, 1, 2, 3]
        } else {
            (0..4).filter(|ch| dmask >> ch & 1 != 0).collect()
        };
        let mut xs = Vec::new();
        for ch in channels {
            let x = match gathered {
                Some(g) => g[ch as usize],
                None => self.s.m.extract(c, r, ch),
            };
            xs.push(if *d16 {
                // shortcut: d16 results are taken as floats (rounded to
                // nearest even); integer formats would keep 16 bits.
                let i32t = self.s.t.i32;
                self.s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[x])
            } else {
                self.as_int(x)
            });
        }
        if *d16 {
            // Two channels per VGPR, low half first (an odd last high half 0).
            let k16 = self.s.m.i32(16);
            xs = xs
                .chunks(2)
                .map(|p| match *p {
                    [lo, hi] => {
                        let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                        self.s.m.bin(c, Bin::Or, lo, hi)
                    }
                    _ => p[0],
                })
                .collect();
        }
        for (k, x) in xs.into_iter().enumerate() {
            self.write(inst, Reg::V(reg + k as u8), x, guard);
        }
        Ok(())
    }

    /// The direction a cube sample's face coordinates stand for: the
    /// console takes s and t in [1, 2] (`v_cubesc`/`v_cubetc` over
    /// `|v_cubema|`, plus 1.5) and the face id (`v_cubeid`), which the
    /// host's cube sampling turns back into the same texel.
    // shortcut: the view is taken as a cube, not a cube array (whose face
    // operand adds 8 × the slice).
    fn cube_direction(&mut self, s: V, t: V, face: V) -> [V; 3] {
        let c = self.cur;
        let k = |l: &mut Self, v: f32| l.s.m.f32(v.to_bits());
        let (two, three) = (k(self, 2.0), k(self, 3.0));
        let u = self.s.m.bin(c, Bin::Mul, s, two);
        let u = self.s.m.bin(c, Bin::Sub, u, three);
        let v = self.s.m.bin(c, Bin::Mul, t, two);
        let v = self.s.m.bin(c, Bin::Sub, v, three);
        let z = self.s.m.f32(0x8000_0000);
        let (nu, nv) = (
            self.s.m.bin(c, Bin::Sub, z, u),
            self.s.m.bin(c, Bin::Sub, z, v),
        );
        let (one, mone) = (k(self, 1.0), k(self, -1.0));
        let f = self.s.m.cast(c, Cast::FpToUi, face, self.s.t.i32);
        // Per face +x, -x, +y, -y, +z, -z.
        let table = [
            [one, mone, u, u, u, nu],
            [nv, nv, one, mone, nv, nv],
            [nu, u, v, nv, one, mone],
        ];
        table.map(|row| {
            let mut r = row[0];
            for (n, &x) in row.iter().enumerate().skip(1) {
                let kn = self.s.m.i32(n as u32);
                let is = self.s.m.cmp(c, pred::EQ, f, kn);
                r = self.s.m.select(c, is, x, r);
            }
            r
        })
    }

    fn written_dword(&mut self, byte: V) {
        let handle = self.s.root_uav_handle(super::write_pages::SLOT);
        let c = self.cur;
        let shift = self.s.m.i32(16);
        let page = self.s.m.bin(c, Bin::LShr, byte, shift);
        let ty = self.s.t.i32;
        let first = self
            .s
            .op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, ty, 118, &[page]);
        let other = self.s.m.cmp(c, pred::NE, first, page);
        let leader = self
            .s
            .op(c, "waveIsFirstLane", Attr::NoUnwind, self.s.t.i1, 110, &[]);
        self.s.flags |= flags::WAVE_OPS;
        let unique = self.s.m.bin(c, Bin::Or, other, leader);
        let at = self.begin_guarded(Some(unique));
        let c = self.cur;
        let [five, two, mask, one] = [5, 2, 31, 1].map(|n| self.s.m.i32(n));
        let word = self.s.m.bin(c, Bin::LShr, page, five);
        let offset = self.s.m.bin(c, Bin::Shl, word, two);
        let bit = self.s.m.bin(c, Bin::And, page, mask);
        let bit = self.s.m.bin(c, Bin::Shl, one, bit);
        let undef = self.s.m.undef(ty);
        self.s.op(
            c,
            "atomicBinOp.i32",
            Attr::NoUnwind,
            ty,
            78,
            &[handle, two, offset, undef, undef, bit],
        );
        self.end_guarded(at, &[]);
    }

    fn buffer(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        self.root_copy = None;
        let Fields::Buffer {
            data,
            addr,
            soffset,
            offset,
            offen,
            idxen,
            format,
            lds,
            tfe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        let name = inst.name();
        if name == "buffer_gl0_inv" || name == "buffer_gl1_inv" {
            // The host has no console buffer cache to invalidate.
            return Ok(());
        }
        if *lds || *tfe {
            return Err("a buffer access to LDS or with tfe");
        }
        if format.is_some() && !name.starts_with("tbuffer_load_format_") {
            return Err(name);
        }
        let site = (b, i);
        let guard = self.memory_guard(b, i)?;
        let c = self.cur;
        let store = name.starts_with("buffer_store_");
        // DXIL atomic operations: add, and, or, xor, signed and unsigned
        // min and max, exchange; compare-exchange apart.
        let atomic = match name.strip_prefix("buffer_atomic_") {
            None => None,
            // Subtraction: an add of the operand's two's complement (as the
            // memory and image atomics do).
            Some("add") | Some("sub") => Some(0),
            Some("and") => Some(1),
            Some("or") => Some(2),
            Some("xor") => Some(3),
            Some("smin") => Some(4),
            Some("smax") => Some(5),
            Some("umin") => Some(6),
            Some("umax") => Some(7),
            Some("swap") => Some(8),
            Some("cmpswap") => Some(u32::MAX),
            Some(_) => return Err(name),
        };
        // Byte and 16-bit accesses: bits, and whether a load sign-extends.
        let narrow = match name {
            "buffer_load_ubyte" | "buffer_store_byte" => Some((8, false)),
            "buffer_load_sbyte" => Some((8, true)),
            "buffer_load_ushort" | "buffer_store_short" => Some((16, false)),
            "buffer_load_sshort" => Some((16, true)),
            _ => None,
        };
        // d16: two 16-bit channels per VGPR, low half first (buffer and
        // tbuffer formats alike).
        let d16 = name.contains("_format_d16_");
        let plain = name.replace("_format_d16_", "_format_");
        let (typed, count) = match plain
            .strip_prefix("buffer_load_")
            .or(plain.strip_prefix("buffer_store_"))
            .or(plain.strip_prefix("tbuffer_load_"))
        {
            _ if atomic.is_some() || narrow.is_some() => (false, 1),
            Some("dword") => (false, 1),
            Some("dwordx2") => (false, 2),
            Some("dwordx3") => (false, 3),
            Some("dwordx4") => (false, 4),
            Some("format_x") => (true, 1),
            Some("format_xy") => (true, 2),
            Some("format_xyz") => (true, 3),
            Some("format_xyzw") => (true, 4),
            _ => return Err(name),
        };
        let Operand::Vector { reg: areg, .. } = *addr else {
            return Err("a buffer address");
        };
        let vaddr = |l: &mut Self, k: u8| -> Result<V, Why> {
            let v = inst.read(Reg::V(areg + k)).ok_or("a buffer address")?;
            l.i32_of(v)
        };
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked buffer")?;
        // A raw view over the program's own constant data. Check each
        // component against the descriptor before adding it to the code base.
        if let Source::Built {
            address,
            bits,
            words: [records, flags],
        } = src
            && address.param == CODE
        {
            if !name.starts_with("buffer_load_dword")
                || *idxen
                || !matches!(
                    soffset,
                    Operand::Scalar { code: NULL, .. } | Operand::Const(128)
                )
                || *bits != 0
                || flags & 0xF080_0000 != 0x3000_0000
                || address.dynamic.is_some()
                || address.dynamic2.is_some()
            {
                return Err("a descriptor built around a table in the code");
            }
            let base = address.offset;
            if !base.is_multiple_of(4)
                || u64::from(base) + u64::from(*records) > self.x.native.code.len() as u64
            {
                return Err("a buffer descriptor outside the code table");
            }
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            let zero = self.s.m.i32(0);
            let lane_offset = if *offen { vaddr(self, 0)? } else { zero };
            let base = self.s.m.i32(base);
            for k in 0..count {
                let delta = u32::from(*offset) + 4 * k;
                let value = if let Some(max_lane_offset) = records.checked_sub(delta + 4) {
                    // The VGPR is unsigned. This comparison also rejects a
                    // negative index and a sum that would wrap to a small offset.
                    let limit = self.s.m.i32(max_lane_offset);
                    let inside = self.s.m.cmp(c, pred::IULE, lane_offset, limit);
                    let delta = self.s.m.i32(delta);
                    let relative = self.s.m.bin(c, Bin::Add, lane_offset, delta);
                    let relative = self.s.m.select(c, inside, relative, zero);
                    let byte = self.s.m.bin(c, Bin::Add, base, relative);
                    let word = self.code_dword(byte)?;
                    self.s.m.select(c, inside, word, zero)
                } else {
                    zero
                };
                self.write(inst, Reg::V(reg + k as u8), value, guard);
            }
            return Ok(());
        }
        let index = if *idxen { Some(vaddr(self, 0)?) } else { None };
        let mut off = self.s.m.i32(u32::from(*offset));
        if *offen {
            let o = vaddr(self, u8::from(*idxen))?;
            off = self.s.m.bin(c, Bin::Add, off, o);
        }
        if !matches!(
            soffset,
            Operand::Scalar { code: NULL, .. } | Operand::Const(128)
        ) {
            let so = self.operand(inst, soffset)?;
            off = self.s.m.bin(c, Bin::Add, off, so);
        }
        let used = self.used_kind(src);
        let log_write = self.write_pages
            && self.table_place(src) == Some(super::write_pages::TABLE)
            && (store || atomic.is_some());
        let place = typed.then(|| self.table_place(src)).flatten().filter(|p| {
            self.halves_only.contains(p) && (d16 || self.format_load_read_as_halves(inst))
        });
        let halves = place.is_some();
        if let Some(place) = place {
            self.half_views.insert(place);
        }
        let (base, extra) = self.built_offset(src)?;
        if base != 0 {
            let b = self.s.m.i32(base);
            off = self.s.m.bin(c, Bin::Add, off, b);
        }
        if let Some(x) = extra {
            off = self.s.m.bin(c, Bin::Add, off, x);
        }
        // A buffer the program picks from the view heap by an index it
        // computes: no used-resource entry gives its stride, the host's
        // table by heap slot does; the access becomes a raw one at the
        // element's byte. (Also tells the host this shader reads such
        // buffers.)
        let mut index = index;
        if let Some(stride) = self.slot_stride(src)?
            && let Some(element) = index
            && !typed
            && used.is_none()
        {
            let at = self.s.m.bin(c, Bin::Mul, element, stride);
            off = self.s.m.bin(c, Bin::Add, at, off);
            index = None;
        }
        // A structured buffer by its used-resource entry's stride: raw
        // bytes too. The host makes its buffer views raw (a raw read
        // through a structured view gives zeros on NVIDIA), and one kind
        // of view can then serve every shader that reads the buffer.
        if let (Some(element), Some(u)) = (index, used)
            && !typed
            && u.kind != ResourceType::Cbv
            && u.stride >= 4
            && u.stride.is_multiple_of(4)
        {
            let k = self.s.m.i32(u.stride);
            let at = self.s.m.bin(c, Bin::Mul, element, k);
            off = self.s.m.bin(c, Bin::Add, at, off);
            index = None;
        }
        if used.is_some_and(|u| u.kind == ResourceType::Cbv) && !typed {
            // A constant buffer read per lane (a dynamically indexed array).
            // shortcut: the console's CBV descriptor is taken to have a 16-byte
            // stride, as the vector loads of whole rows suggest.
            let raw = self.constants_raw(site, src)?;
            let h = match raw {
                Some(h) => h,
                None => self.handle(site, src, false, (13, 0x1_0000))?,
            };
            let byte = match index {
                Some(i) => {
                    let sixteen = self.s.m.i32(16);
                    let rows = self.s.m.bin(c, Bin::Mul, i, sixteen);
                    self.s.m.bin(c, Bin::Add, rows, off)
                }
                None => off,
            };
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            for k in 0..count {
                let four = self.s.m.i32(4 * k);
                let a = self.s.m.bin(c, Bin::Add, byte, four);
                let x = match raw {
                    Some(_) => self.raw_dwords(h, a, 1)[0],
                    None => self.cbuffer_dword(h, a),
                };
                self.write(inst, Reg::V(reg + k as u8), x, guard);
            }
            return Ok(());
        }
        if self.root_address(src).is_some() {
            // Title memory by address: the byte in the host copy from here on.
            if let Some(element) = index {
                if used.is_none_or(|u| u.stride != 1) {
                    return Err("an indexed access through a root view by address");
                }
                off = self.s.m.bin(c, Bin::Add, element, off);
                index = None;
            }
            if let Some((_, byte)) = self.root_memory(src, off, guard, store || atomic.is_some()) {
                off = byte;
            }
        }
        let c = self.cur;
        let uav = store || atomic.is_some() || used.is_some_and(|u| u.kind == ResourceType::Uav);
        let mut u = if uav { 0x1000 } else { 0 };
        if uav && !typed && self.entry(src).is_some_and(|e| self.coherent.contains(&e)) {
            u |= 0x4000;
        }
        if log_write
            && (typed
                || count != 1
                || narrow.is_some()
                || index.is_some() && used.is_none_or(|u| u.stride != 1))
        {
            return Err("unexpected culling output layout");
        }
        let iu = self.s.m.undef(self.s.t.i32);
        if let Some((bits, signed)) = narrow {
            // Below a dword: raw buffers are read and written in dwords on
            // 4 bytes, so the dword that holds the value is read and
            // shifted, or changed with two atomic operations that touch
            // only the value's own bits (other lanes may write the rest of
            // the dword at the same time). A 16-bit value at a dword's
            // last byte continues in the next dword.
            let byte = match index {
                None => off,
                Some(index) if used.is_some_and(|u| u.stride == 1) => {
                    self.s.m.bin(c, Bin::Add, index, off)
                }
                Some(_) => return Err("a byte or 16-bit buffer access by index"),
            };
            let h = self.handle(site, src, false, (11 | u, 0))?;
            let byte = self.at(h, byte, bits / 8);
            let k3 = self.s.m.i32(3);
            let within = self.s.m.bin(c, Bin::And, byte, k3);
            let aligned = self.s.m.bin(c, Bin::Sub, byte, within);
            let shift = self.s.m.bin(c, Bin::Shl, within, k3);
            let four = self.s.m.i32(4);
            let next = self.s.m.bin(c, Bin::Add, aligned, four);
            let ones = self.s.m.i32(if bits == 8 { 0xff } else { 0xffff });
            let zero = self.s.m.i32(0);
            let k8 = self.s.m.i32(8);
            let straddles = self.s.m.cmp(c, pred::EQ, within, k3);
            if !store {
                let mask = self.s.m.i8(1);
                let align = self.s.m.i32(4);
                let dword = |l: &mut Self, at: V| {
                    let r = l.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        l.s.t.res_ret,
                        139,
                        &[h, at, iu, mask, align],
                    );
                    let f = l.s.m.extract(c, r, 0);
                    l.as_int(f)
                };
                let low = dword(self, aligned);
                let mut x = self.s.m.bin(c, Bin::LShr, low, shift);
                if bits == 16 {
                    let high = dword(self, next);
                    let high = self.s.m.bin(c, Bin::Shl, high, k8);
                    let high = self.s.m.select(c, straddles, high, zero);
                    x = self.s.m.bin(c, Bin::Or, x, high);
                }
                x = self.s.m.bin(c, Bin::And, x, ones);
                if signed {
                    let up = self.s.m.i32(32 - bits);
                    x = self.s.m.bin(c, Bin::Shl, x, up);
                    x = self.s.m.bin(c, Bin::AShr, x, up);
                }
                let Some(Operand::Vector { reg, .. }) = *data else {
                    return Err("a buffer result");
                };
                self.write(inst, Reg::V(reg), x, guard);
                return Ok(());
            }
            let d = data.as_ref().ok_or("buffer store data")?;
            let v = self.vgprs(inst, d, 1)?[0];
            let v = self.s.m.bin(c, Bin::And, v, ones);
            let all = self.s.m.i32(u32::MAX);
            let clear = self.s.m.bin(c, Bin::Shl, ones, shift);
            let keep = self.s.m.bin(c, Bin::Xor, clear, all);
            let set = self.s.m.bin(c, Bin::Shl, v, shift);
            let keep_next = self.s.m.i32(0xffff_ff00);
            let set_next = self.s.m.bin(c, Bin::LShr, v, k8);
            let (and, or) = (self.s.m.i32(1), self.s.m.i32(2));
            let i32t = self.s.t.i32;
            let at = self.begin_guarded(guard);
            for (op, x) in [(and, keep), (or, set)] {
                let args = [h, op, aligned, iu, iu, x];
                self.s
                    .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
            }
            if bits == 16 {
                let second = self.begin_guarded(Some(straddles));
                for (op, x) in [(and, keep_next), (or, set_next)] {
                    let args = [h, op, next, iu, iu, x];
                    self.s
                        .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
                }
                self.end_guarded(second, &[]);
            }
            self.end_guarded(at, &[]);
            return Ok(());
        }
        if let Some(op) = atomic {
            let d = data.as_ref().ok_or("buffer atomic data")?;
            let vals = self.vgprs(inst, d, if op == u32::MAX { 2 } else { 1 })?;
            let (h, coords) = match index {
                // A raw buffer (stride 1) read by index: the index is the byte.
                Some(index) if used.is_some_and(|u| u.stride == 1) => {
                    let byte = self.s.m.bin(c, Bin::Add, index, off);
                    (self.handle(site, src, false, (11 | u, 0))?, [byte, iu, iu])
                }
                Some(index) => {
                    let stride = used.map_or(0, |u| u.stride);
                    if stride < 4 || !stride.is_multiple_of(4) {
                        return Err("a structured buffer of unknown stride");
                    }
                    let h = self.handle(site, src, false, (12 | u, stride))?;
                    (h, [index, off, iu])
                }
                None => (self.handle(site, src, false, (11 | u, 0))?, [off, iu, iu]),
            };
            let told = coords[0];
            let mut coords = coords;
            coords[0] = self.at(h, coords[0], 4);
            let Operand::Vector { reg, .. } = *d else {
                return Err("buffer atomic data");
            };
            let returns = matches!(inst.fields, Fields::Buffer { cache, .. } if cache.glc);
            let old = match inst.read(Reg::V(reg)) {
                Some(v) if returns => self.i32_of(v)?,
                _ => self.s.m.i32(0),
            };
            let at = self.begin_guarded(guard);
            let i32t = self.s.t.i32;
            if log_write {
                self.written_dword(told);
            }
            let r = if op == u32::MAX {
                // cmpswap: data is (new, compare).
                let mut args = vec![h];
                args.extend(coords);
                args.extend([vals[1], vals[0]]);
                self.s.op(
                    self.cur,
                    "atomicCompareExchange.i32",
                    Attr::NoUnwind,
                    i32t,
                    79,
                    &args,
                )
            } else {
                let mut args = vec![h, self.s.m.i32(op)];
                args.extend(coords);
                let x = if name == "buffer_atomic_sub" {
                    let z = self.s.m.i32(0);
                    self.s.m.bin(self.cur, Bin::Sub, z, vals[0])
                } else {
                    vals[0]
                };
                args.push(x);
                self.s
                    .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args)
            };
            let r = self.end_guarded(at, &[(r, old)])[0];
            if returns {
                self.write(inst, Reg::V(reg), r, None);
            }
            return Ok(());
        }
        if store {
            let regs = if d16 { count.div_ceil(2) } else { count };
            let mut vals =
                self.vgprs(inst, data.as_ref().ok_or("buffer store data")?, regs as u8)?;
            if d16 {
                let integer = if typed && !halves {
                    self.integer_view(src)?
                } else {
                    None
                };
                let mut wide = Vec::new();
                for k in 0..count {
                    let mut x = vals[(k / 2) as usize];
                    if k % 2 == 1 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(c, Bin::LShr, x, k16);
                    }
                    if halves {
                        let low = self.s.m.i32(0xffff);
                        wide.push(self.s.m.bin(c, Bin::And, x, low));
                        continue;
                    }
                    let f32t = self.s.t.f32;
                    let f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                    let mut w = self.as_int(f);
                    if let Some((int, signed)) = integer {
                        let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
                        let zero_ext = self.s.m.bin(c, Bin::And, x, low);
                        let up = self.s.m.bin(c, Bin::Shl, x, k16);
                        let sign_ext = self.s.m.bin(c, Bin::AShr, up, k16);
                        let n = self.s.m.select(c, signed, sign_ext, zero_ext);
                        w = self.s.m.select(c, int, n, w);
                    }
                    wide.push(w);
                }
                vals = wide;
            }
            let mut args = Vec::new();
            let mut told = None;
            let (op, name) = if typed {
                // shortcut: typed stores are taken to write all four channels
                // of a float format.
                // One to three channels (`buffer_store_format_x/xy/xyz`): the
                // view's format has that many, the rest filled with 0 (as
                // image stores of a prefix mask). At an offset: refused.
                if count == 0 || count > 4 || *offen || *offset != 0 {
                    return Err("a typed buffer store of some channels or at an offset");
                }
                let component = if halves { 0x405 } else { 0x409 };
                args.push(self.handle(site, src, false, (10 | u, component))?);
                args.extend([index.unwrap_or(self.s.m.i32(0)), iu]);
                let present = vals.len();
                for x in vals {
                    if halves {
                        args.push(x);
                    } else {
                        let f = self.as_float(x);
                        args.push(self.nan_guard(f, false));
                    }
                }
                for _ in present..4 {
                    args.push(if halves {
                        self.s.m.i32(0)
                    } else {
                        self.s.m.f32(0)
                    });
                }
                (
                    69,
                    if halves {
                        "bufferStore.i32"
                    } else {
                        "bufferStore.f32"
                    },
                )
            } else {
                match index {
                    // A raw buffer (stride 1) written by index: the index is the byte.
                    Some(index) if used.is_some_and(|u| u.stride == 1) => {
                        let byte = self.s.m.bin(c, Bin::Add, index, off);
                        let h = self.handle(site, src, false, (11 | u, 0))?;
                        told = Some(byte);
                        let byte = self.at(h, byte, 4 * count);
                        args.push(h);
                        args.extend([byte, iu]);
                    }
                    Some(index) => {
                        let stride = used.map_or(0, |u| u.stride);
                        if stride < 4 || !stride.is_multiple_of(4) {
                            return Err("a structured buffer of unknown stride");
                        }
                        args.push(self.handle(site, src, false, (12 | u, stride))?);
                        args.extend([index, off]);
                    }
                    None => {
                        let h = self.handle(site, src, false, (11 | u, 0))?;
                        told = Some(off);
                        let off = self.at(h, off, 4 * count);
                        args.push(h);
                        args.extend([off, iu]);
                    }
                }
                args.extend(&vals);
                args.resize(3 + 4, iu);
                (140, "rawBufferStore.i32")
            };
            args.push(self.s.m.i8(if typed { 0xF } else { (1u8 << count) - 1 }));
            if !typed {
                args.push(self.s.m.i32(4));
            }
            let at = self.begin_guarded(guard);
            let void = self.s.t.void;
            if log_write {
                self.written_dword(told.unwrap_or(args[1]));
            }
            self.s.op(self.cur, name, Attr::NoUnwind, void, op, &args);
            self.end_guarded(at, &[]);
            return Ok(());
        }
        if let Some(f) = *format {
            if index.is_some() {
                return Err("a typed-format load by index");
            }
            let h = self.handle(site, src, false, (11 | u, 0))?;
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            let bytes =
                buffer_format(f).map_or(4, |(bits, _)| bits.iter().sum::<u32>().div_ceil(8));
            let off = self.at(h, off, bytes);
            let mut xs = self.format_load(h, off, f, count)?;
            if d16 {
                xs = self.d16_channels(f, xs)?;
            }
            for (k, x) in xs.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + k as u8), x, guard);
            }
            return Ok(());
        }
        let mut raw: Option<(V, Vec<V>)> = None;
        let r = if typed {
            if *offen || matches!(off, V::Inst(_)) || *offset != 0 {
                return Err("a typed buffer load at an offset");
            }
            if uav
                && d16
                && matches!(count, 1 | 2 | 4)
                && self.raw_typed_loads
                && let Some(index) = index
                && let Some(word) = self.slot_word(src, true)?
            {
                let size = 2 * count;
                let bits = self
                    .s
                    .m
                    .i32(super::shader::VIEW_RAW_HALF | super::shader::VIEW_STRIDE_BITS);
                let want = self.s.m.i32(super::shader::VIEW_RAW_HALF | size);
                let kind = self.s.m.bin(c, Bin::And, word, bits);
                let taken = self.s.m.cmp(c, pred::EQ, kind, want);
                let h = self.handle(site, src, false, (11 | u, 0))?;
                let k = self.s.m.i32(size);
                let byte = self.s.m.bin(c, Bin::Mul, index, k);
                let k3 = self.s.m.i32(3);
                let within = self.s.m.bin(c, Bin::And, byte, k3);
                let aligned = self.s.m.bin(c, Bin::Sub, byte, within);
                let dwords = count.div_ceil(2);
                let aligned = self.at(h, aligned, 4 * dwords);
                let (mask, align) = (self.s.m.i8((1u8 << dwords) - 1), self.s.m.i32(4));
                let l = self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, aligned, iu, mask, align],
                );
                let mut ws = Vec::new();
                for d in 0..dwords {
                    let f = self.s.m.extract(c, l, d);
                    ws.push(self.as_int(f));
                }
                if count == 1 {
                    let sh = self.s.m.bin(c, Bin::Shl, within, k3);
                    let x = self.s.m.bin(c, Bin::LShr, ws[0], sh);
                    let low = self.s.m.i32(0xFFFF);
                    ws[0] = self.s.m.bin(c, Bin::And, x, low);
                }
                raw = Some((taken, ws));
            }
            if uav {
                self.s.flags |= flags::TYPED_UAV_LOADS;
            }
            let index = index.unwrap_or(self.s.m.i32(0));
            if halves {
                let h = self.handle(site, src, false, (10 | u, 0x405))?;
                let i32t = self.s.t.i32;
                let ret = self.s.m.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
                self.s.op(
                    c,
                    "bufferLoad.i32",
                    Attr::ReadOnly,
                    ret,
                    68,
                    &[h, index, iu],
                )
            } else {
                let h = self.handle(site, src, false, (10 | u, 0x409))?;
                self.s.op(
                    c,
                    "bufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    68,
                    &[h, index, iu],
                )
            }
        } else {
            let mask = self.s.m.i8((1u8 << count) - 1);
            let align = self.s.m.i32(4);
            match index {
                // A raw buffer (stride 1) read by index: the index is the byte.
                Some(index) if used.is_some_and(|u| u.stride == 1) => {
                    let byte = self.s.m.bin(c, Bin::Add, index, off);
                    let h = self.handle(site, src, false, (11 | u, 0))?;
                    let byte = self.at(h, byte, 4 * count);
                    self.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, byte, iu, mask, align],
                    )
                }
                Some(index) => {
                    let stride = used.map_or(0, |u| u.stride);
                    if stride < 4 || !stride.is_multiple_of(4) {
                        return Err("a structured buffer of unknown stride");
                    }
                    let h = self.handle(site, src, false, (12 | u, stride))?;
                    self.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, index, off, mask, align],
                    )
                }
                None => {
                    let h = self.handle(site, src, false, (11 | u, 0))?;
                    let off = self.at(h, off, 4 * count);
                    self.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, off, iu, mask, align],
                    )
                }
            }
        };
        let Some(Operand::Vector { reg, .. }) = *data else {
            return Err("a buffer result");
        };
        if d16 {
            let integer = if typed && !halves {
                self.integer_view(src)?
            } else {
                None
            };
            let k16 = self.s.m.i32(16);
            let i32t = self.s.t.i32;
            for k in 0..count.div_ceil(2) {
                let mut x = None;
                for ch in (2 * k..(2 * k + 2).min(count)).rev() {
                    let f = self.s.m.extract(c, r, ch);
                    let h = if halves {
                        let low = self.s.m.i32(0xffff);
                        self.s.m.bin(c, Bin::And, f, low)
                    } else {
                        let mut h = self
                            .s
                            .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
                        if let Some((int, _)) = integer {
                            let bits = self.as_int(f);
                            let low = self.s.m.i32(0xFFFF);
                            let low = self.s.m.bin(c, Bin::And, bits, low);
                            h = self.s.m.select(c, int, low, h);
                        }
                        h
                    };
                    x = Some(match x {
                        Some(hi) => {
                            let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                            self.s.m.bin(c, Bin::Or, h, hi)
                        }
                        None => h,
                    });
                }
                let mut x = x.expect("a channel");
                if let Some((taken, ws)) = &raw {
                    x = self.s.m.select(c, *taken, ws[k as usize], x);
                }
                self.write(inst, Reg::V(reg + k as u8), x, guard);
            }
            return Ok(());
        }
        for k in 0..count {
            let x = self.s.m.extract(c, r, k);
            let x = if halves { x } else { self.as_int(x) };
            self.write(inst, Reg::V(reg + k as u8), x, guard);
        }
        Ok(())
    }

    fn export(&mut self, b: usize, i: usize) -> Result<(), Why> {
        let e = *self
            .exports
            .get(&(b, i))
            .ok_or("an export I/O raising did not see")?;
        let formats = match &self.x.native.io {
            StageIo::Ps { formats, .. } => *formats,
            _ => None,
        };
        let mask = (0..4).fold(0u8, |m, c| m | u8::from(e.values[c].is_some()) << c);
        export_format_fits(formats, e.target, mask, e.compressed)?;
        let guard = self.guard(b, i)?;
        let mesh = self.s.mesh.is_some();
        let c = self.cur;
        if let Some(g) = guard
            && !mesh
        {
            let guards = &self.x.st.guards[b];
            let killed_later = self.s.pixel
                && (i + 1..guards.len()).any(|j| {
                    guards[j] == guards[i] && self.exports.get(&(b, j)).is_some_and(|e| e.done)
                });
            if !(e.done && self.s.pixel) && !killed_later {
                return Err("a conditional export");
            }
            if e.done {
                let t = self.s.m.bool(true);
                let kill = self.s.m.bin(c, Bin::Xor, g, t);
                self.s
                    .op(c, "discard", Attr::NoUnwind, self.s.t.void, 82, &[kill]);
            }
        }
        if mesh && e.target == Target::Primitive {
            return self.emit_indices(e, guard);
        }
        let param_row = |usage: Usage, row: u8| match usage {
            // The 2020 compiler leaves a mesh program's first entry zeroed
            // (usage "position"): its row is the one no other entry names.
            Usage::Other(0) if mesh => self.unnamed_row(),
            _ => Some(row),
        };
        // (output element, channel) per exported channel; per-primitive
        // outputs are elements of `prims`.
        let mut stores = Vec::new();
        let primitive = matches!(e.target, Target::PrimitiveParam { .. });
        let outputs = if primitive {
            &self.s.prims
        } else {
            &self.s.outputs
        };
        let by_kind = |kind: u8| outputs.iter().position(|o| o.kind == kind);
        // 16-bit vertex outputs: the halves each dword carries, as (output
        // element, channel, high half) per channel.
        let halves = match e.target {
            Target::Param { usage, row } => {
                param_row(usage, row).and_then(|r| self.half_outputs.get(&r).map(|&h| (r, h)))
            }
            _ => None,
        };
        if let Some((row, (pack2, _))) = halves {
            let packs: Vec<(u8, Option<u8>)> = self
                .half_outputs
                .iter()
                .filter(|(_, h)| h.0)
                .map(|(&r, h)| (r, h.1))
                .collect();
            for ch in 0..4u8 {
                let Some(value) = e.values[usize::from(ch)] else {
                    continue;
                };
                for high in [false, true] {
                    let h = 2 * ch + u8::from(high);
                    let src = if pack2 {
                        packed_half(outputs, &packs, row, h)
                    } else {
                        (!high).then_some((row, ch))
                    };
                    let found = src.and_then(|(r, c)| {
                        outputs.iter().position(|o| {
                            o.row == Some(u32::from(r)) && c >= o.col && c < o.col + o.cols
                        })
                    });
                    if let Some(id) = found {
                        let col = src.expect("found").1 - outputs[id].col;
                        stores.push((id, col, value, Some(high)));
                    }
                }
            }
        }
        for ch in 0..4u8 {
            let Some(value) = e.values[usize::from(ch)] else {
                continue;
            };
            if halves.is_some() {
                break;
            }
            let found = match e.target {
                Target::Color(n) => outputs
                    .iter()
                    .position(|o| o.kind == 16 && o.row == Some(u32::from(n)))
                    .map(|id| (id, ch)),
                Target::Position(0) => by_kind(3).map(|id| (id, ch)),
                Target::Depth => match ch {
                    0 => by_kind(17)
                        .or(by_kind(18))
                        .or(by_kind(19))
                        .map(|id| (id, 0)),
                    1 => by_kind(20).map(|id| (id, 0)),
                    2 => by_kind(14).map(|id| (id, 0)),
                    _ => None,
                },
                Target::Param { usage, row } | Target::PrimitiveParam { usage, row } => {
                    let row = param_row(usage, row);
                    outputs
                        .iter()
                        .position(|o| {
                            row.is_some_and(|r| o.row == Some(u32::from(r)))
                                && ch >= o.col
                                && ch < o.col + o.cols
                        })
                        .map(|id| (id, ch - outputs[id].col))
                }
                Target::Null | Target::Unread => None,
                Target::Position(n @ 1..=2) => {
                    // shortcut: without the misc vector (point size, render
                    // target or viewport index) pos1 and pos2 carry the clip
                    // then cull distances, in semantic order.
                    if outputs.iter().any(|o| matches!(o.kind, 4 | 5)) {
                        return Err("render-target or viewport index exports");
                    }
                    let mut dists: Vec<usize> = (0..outputs.len())
                        .filter(|&i| matches!(outputs[i].kind, 6 | 7))
                        .collect();
                    dists.sort_by_key(|&i| (outputs[i].kind, outputs[i].index));
                    let flat: Vec<(usize, u8)> = dists
                        .iter()
                        .flat_map(|&i| (0..outputs[i].cols).map(move |c| (i, c)))
                        .collect();
                    // Channels past the distances the signature declares are
                    // ones the clipper does not enable (`PA_CL_VS_OUT_CNTL`).
                    let k = usize::from(n - 1) * 4 + usize::from(ch);
                    flat.get(k).copied()
                }
                Target::Position(_) => return Err("clip, cull or point-size exports"),
                Target::Primitive => return Err("a primitive export"),
            };
            if let Some((id, col)) = found {
                // A compressed export (FP16, the one `export_format_fits` lets through):
                // channel `ch` is the low (even) or high (odd) half of its dword, which
                // `values[ch]` already is (the decoder reads channel c from VSRC(c / 2)).
                stores.push((id, col, value, e.compressed.then_some(ch & 1 == 1)));
            }
        }
        if e.compressed
            && stores
                .iter()
                .any(|s| elements(self, primitive)[s.0].comp != 9)
        {
            return Err("a 16-bit float export to an output not declared float");
        }
        fn elements<'l>(l: &'l mut Lower, primitive: bool) -> &'l mut Vec<SigElement> {
            if primitive {
                &mut l.s.prims
            } else {
                &mut l.s.outputs
            }
        }
        if stores
            .iter()
            .any(|s| s.3.is_none() && elements(self, primitive)[s.0].half)
        {
            return Err("a 16-bit output the stage data does not mark");
        }
        // A mesh lane writes its own vertex or primitive, where it exports.
        let at = if mesh {
            let flat = self.mesh_thread();
            let limit = if let Some(m) = self.s.mesh {
                if primitive {
                    m.max_primitives
                } else {
                    m.max_vertices
                }
            } else {
                0
            };
            let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
            let mesh_guard = if limit > 0 && threads > limit {
                let lim = self.s.m.i32(limit);
                let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, lim);
                match guard {
                    Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                    None => Some(in_bounds),
                }
            } else {
                guard
            };
            self.begin_guarded(mesh_guard)
        } else {
            None
        };
        let (name, opcode) = match (mesh, primitive) {
            (false, _) => ("storeOutput", 5),
            (true, false) => ("storeVertexOutput", 171),
            (true, true) => ("storePrimitiveOutput", 172),
        };
        let sick = if self.sick && matches!(e.target, Target::Color(0)) {
            let inst = &self.x.p.blocks[b].insts[i];
            let c = self.cur;
            let zero = self.s.m.i32(0);
            let (mut first, mut second) = (zero, zero);
            let mut seen = Vec::new();
            for value in e.values.iter().flatten() {
                let reg = inst.reads.iter().find_map(|&(r, v)| match r {
                    Reg::V(n) if v == *value => Some(n),
                    _ => None,
                });
                let Some(reg) = reg else { continue };
                if seen.contains(&reg) {
                    continue;
                }
                seen.push(reg);
                let mark = self.sick_mark(reg);
                let mark = self.s.m.load(c, mark);
                let none = self.s.m.cmp(c, pred::EQ, first, zero);
                let other = self.s.m.cmp(c, pred::NE, mark, first);
                let none2 = self.s.m.cmp(c, pred::EQ, second, zero);
                let take2 = self.s.m.bin(c, Bin::And, other, none2);
                let some = self.s.m.cmp(c, pred::NE, first, zero);
                let take2 = self.s.m.bin(c, Bin::And, take2, some);
                second = self.s.m.select(c, take2, mark, second);
                first = self.s.m.select(c, none, mark, first);
            }
            let f32t = self.s.t.f32;
            let low = self.s.m.i32(2047);
            let k11 = self.s.m.i32(11);
            let k15 = self.s.m.i32(15);
            let k4 = self.s.m.i32(4);
            let k5 = self.s.m.i32(5);
            let r = self.s.m.bin(c, Bin::And, first, low);
            let g = self.s.m.bin(c, Bin::And, second, low);
            let h1 = self.s.m.bin(c, Bin::LShr, first, k11);
            let h1 = self.s.m.bin(c, Bin::And, h1, k15);
            let h2 = self.s.m.bin(c, Bin::LShr, second, k11);
            let h2 = self.s.m.bin(c, Bin::And, h2, k15);
            let h2 = self.s.m.bin(c, Bin::Shl, h2, k4);
            let high = self.s.m.bin(c, Bin::Or, h1, h2);
            let high = self.s.m.bin(c, Bin::Shl, high, k5);
            let base = self.s.m.i32(32768);
            let blue = self.s.m.bin(c, Bin::Or, high, base);
            let hit = self.s.m.cmp(c, pred::NE, first, zero);
            let one = self.s.m.f32(1f32.to_bits());
            Some((
                hit,
                [
                    self.s.m.cast(c, Cast::UiToFp, r, f32t),
                    self.s.m.cast(c, Cast::UiToFp, g, f32t),
                    self.s.m.cast(c, Cast::UiToFp, blue, f32t),
                    one,
                ],
            ))
        } else {
            None
        };
        for (id, col, value, half) in stores {
            let mut x = self.i32_of(value)?;
            if let Some(high) = half {
                // An f16 half, declared a 32-bit float on the host.
                let c = self.cur;
                if high {
                    let k16 = self.s.m.i32(16);
                    x = self.s.m.bin(c, Bin::LShr, x, k16);
                } else if e.compressed {
                    // Only the low half, whatever the host's conversion does with the bits
                    // above it (the vertex-output path above is left as it was).
                    let low = self.s.m.i32(0xFFFF);
                    x = self.s.m.bin(c, Bin::And, x, low);
                }
                // IEEE widening, exact for every half: zeros of both signs, denormals
                // (normals in f32), infinities and NaNs (see `half_shift`).
                let f32t = self.s.t.f32;
                let f = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                x = self.as_int(f);
            }
            let pixel = self.s.pixel;
            let el = &mut elements(self, primitive)[id];
            el.usage |= 1 << col;
            let (kind, comp) = (el.kind, el.comp);
            let target = !mesh && pixel && kind == 16 && comp == 9;
            let (suffix, x) = match comp {
                9 if half.is_some() => (".f32", self.as_float(x)),
                9 => {
                    let f = match self.floats.get(&value) {
                        Some(&f) => f,
                        None => self.as_float(x),
                    };
                    (".f32", f)
                }
                _ => (".i32", x),
            };
            let x = if target { self.nan_guard(x, true) } else { x };
            let x = match sick {
                Some((hit, marks)) if suffix == ".f32" && col < 4 => {
                    self.s.m.select(self.cur, hit, marks[usize::from(col)], x)
                }
                _ => x,
            };
            let mut args = vec![
                self.s.m.i32(id as u32),
                self.s.m.i32(0),
                self.s.m.i8(col),
                x,
            ];
            if mesh {
                args.push(self.mesh_thread());
            }
            let void = self.s.t.void;
            self.s.op(
                self.cur,
                &format!("{name}{suffix}"),
                Attr::NoUnwind,
                void,
                opcode,
                &args,
            );
        }
        self.end_guarded(at, &[]);
        Ok(())
    }

    /// Mesh: `exp prim` as the lane's primitive. Each corner takes ten
    /// bits: a 9-bit vertex index and, above it, its edge flag (bits 9, 19
    /// and 29), which only the console's edge-flag rasterisation reads and
    /// which is no part of the index. Bit 31 culls it (all indices 0: no
    /// area).
    fn emit_indices(&mut self, e: &Export, guard: Option<V>) -> Result<(), Why> {
        let v = e.values[0].ok_or("a primitive export without its indices")?;
        let x = self.i32_of(v)?;
        let flat = self.mesh_thread();
        let guard = if let Some(mesh) = self.s.mesh {
            let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
            if threads > mesh.max_primitives {
                let p = self.s.m.i32(mesh.max_primitives);
                let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, p);
                match guard {
                    Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                    None => Some(in_bounds),
                }
            } else {
                guard
            }
        } else {
            guard
        };
        let at = self.begin_guarded(guard);
        let c = self.cur;
        let z = self.s.m.i32(0);
        let mut culled = self.s.m.cmp(c, pred::SLT, x, z);
        // A primitive that names a vertex past the declared count, or one
        // no lane writes (lane n writes vertex n alone), is culled too: the
        // host would read a vertex nothing set, at any position.
        let written = self.s.mesh.map(|m| {
            m.max_vertices
                .min(self.s.threads.map_or(u32::MAX, |t| t[0]))
        });
        let mut indices = [z; 3];
        for (k, slot) in indices.iter_mut().enumerate() {
            let (shift, mask) = (self.s.m.i32(10 * k as u32), self.s.m.i32(0x1FF));
            let i = self.s.m.bin(c, Bin::LShr, x, shift);
            let i = self.s.m.bin(c, Bin::And, i, mask);
            if let Some(n) = written {
                let n = self.s.m.i32(n);
                let past = self.s.m.cmp(c, pred::IUGE, i, n);
                culled = self.s.m.bin(c, Bin::Or, culled, past);
            }
            *slot = i;
        }
        let mut args = vec![flat];
        for i in indices {
            args.push(self.s.m.select(c, culled, z, i));
        }
        let void = self.s.t.void;
        self.s
            .op(c, "emitIndices", Attr::NoUnwind, void, 169, &args);
        self.end_guarded(at, &[]);
        Ok(())
    }

    /// The per-vertex arbitrary row no mesh output entry names but one
    /// (the 2020 compiler's zeroed entry).
    fn unnamed_row(&self) -> Option<u8> {
        let StageIo::Ms(ms) = &self.x.native.io else {
            return None;
        };
        let named = |r: u32| {
            ms.outputs
                .iter()
                .any(|o| o.param & 0x80 == 0 && o.usage != Usage::Other(0) && u32::from(o.row) == r)
        };
        let free: std::collections::BTreeSet<u32> = self
            .s
            .outputs
            .iter()
            .filter(|o| o.kind == 0)
            .filter_map(|o| o.row)
            .filter(|&r| !named(r))
            .collect();
        match free.into_iter().collect::<Vec<_>>()[..] {
            [r] => u8::try_from(r).ok(),
            _ => None,
        }
    }

    fn exit(&mut self, b: usize) -> Result<(), Stop> {
        let offset = self.x.p.blocks[b]
            .insts
            .last()
            .map_or(self.x.p.blocks[b].offset, |i| i.machine.offset);
        let term = match self.x.st.exits[b] {
            LaneExit::Jump(t)
                if self.shadow_exits && self.x.p.blocks[b].offset == shadow_mask::LIGHT_LATCH =>
            {
                self.count_up(t);
                Term::Br(self.block[t].expect("reachable"))
            }
            LaneExit::Jump(t) if self.counters.contains_key(&t) && self.rpo[t] <= self.rpo[b] => {
                let ok = self.count_iteration(t, pred::IULT);
                let abort = self.abort_block();
                Term::CondBr(ok, self.block[t].expect("reachable"), abort)
            }
            LaneExit::Jump(t) => {
                self.enter_loop(b, t, self.cur);
                Term::Br(self.block[t].expect("reachable"))
            }
            LaneExit::Branch {
                when,
                taken,
                not_taken,
            } => {
                // A negated condition branches the other way round.
                let (cond, taken, not_taken) = match self.x.st.bools.node(when) {
                    _ if self.x.st.wide.contains(&b) => {
                        let c = self
                            .wave_wide(b, when)
                            .map_err(|w| unsupported(offset, w))?;
                        (c, taken, not_taken)
                    }
                    _ if self.x.st.helped.contains(&b) => {
                        let c = self
                            .quad_wide(b, when)
                            .map_err(|w| unsupported(offset, w))?;
                        (c, taken, not_taken)
                    }
                    Some((atom, Bool::TRUE, Bool::FALSE)) => {
                        let a = self
                            .atom(atom, self.cur)
                            .map_err(|w| unsupported(offset, w))?;
                        (a, not_taken, taken)
                    }
                    _ => {
                        let c = self
                            .boolean(when, self.cur)
                            .map_err(|w| unsupported(offset, w))?;
                        (c, taken, not_taken)
                    }
                };
                // A back edge is taken only below the iteration limit.
                let back =
                    |l: &Self, to: usize| l.counters.contains_key(&to) && l.rpo[to] <= l.rpo[b];
                // (No `xor` of a compare: a loop exit testing one hung the
                // AMD driver.)
                let cond = if back(self, taken) {
                    let ok = self.count_iteration(taken, pred::IULT);
                    self.s.m.bin(self.cur, Bin::And, cond, ok)
                } else if back(self, not_taken) {
                    let stop = self.count_iteration(not_taken, pred::IUGE);
                    self.s.m.bin(self.cur, Bin::Or, cond, stop)
                } else if self.shadow_exits && self.x.p.blocks[b].offset == shadow_mask::LIGHT_EXIT
                {
                    let latch_is_taken = self.x.p.blocks[taken].offset == shadow_mask::LIGHT_LATCH;
                    let latch = if latch_is_taken { taken } else { not_taken };
                    let LaneExit::Jump(header) = self.x.st.exits[latch] else {
                        unreachable!()
                    };
                    let count = self.counters[&header].0;
                    let last = self.s.m.i32(self.iteration_limit() - 1);
                    let (compare, op) = if latch_is_taken {
                        (pred::IULT, Bin::And)
                    } else {
                        (pred::IUGE, Bin::Or)
                    };
                    let guard = self.s.m.cmp(self.cur, compare, count, last);
                    self.s.m.tag(guard, Tag::Counter);
                    self.s.m.bin(self.cur, op, cond, guard)
                } else {
                    cond
                };
                // Critical edges get a block of their own, so loops have
                // dedicated exits and preheaders as DXC emits them.
                let (t, f) = (self.edge(b, taken), self.edge(b, not_taken));
                for (to, via) in [(taken, t), (not_taken, f)] {
                    if !back(self, to) {
                        // From an edge block, or from here.
                        let from = if Some(via) == self.block[to] {
                            self.cur
                        } else {
                            via
                        };
                        self.enter_loop(b, to, from);
                    }
                }
                Term::CondBr(cond, t, f)
            }
            LaneExit::End => {
                if self.s.pixel && !self.exported[b] && !self.has_done_export(b) {
                    // A lane leaving without its final export was killed.
                    let t = self.s.m.bool(true);
                    self.s
                        .op(self.cur, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
                }
                Term::Ret
            }
            LaneExit::Indirect => return Err(unsupported(offset, "an indirect jump")),
        };
        let _ = Exit::End;
        self.s.m.terminate(self.cur, term);
        Ok(())
    }

    /// A forward edge into loop header `to` (from DXIL block `via`) starts
    /// its count at 0.
    fn enter_loop(&mut self, _from: usize, to: usize, via: usize) {
        if let Some((_, incoming)) = self.counters.get_mut(&to) {
            let z = self.s.m.i32(0);
            incoming.push((z, via));
        }
    }

    /// A back edge to header `to` (a back edge keeps its block, no
    /// critical-edge block): the count goes up; the result compares it with
    /// [`LOOP_LIMIT`] by `p` (below: go on; at or above: stop).
    fn count_iteration(&mut self, to: usize, p: u8) -> V {
        if self.loop_probe {
            self.loop_probe_capped(to);
        }
        if let Some(tag) = self.fault_tag
            && self
                .s
                .root_uavs
                .iter()
                .any(|r| r.0 == super::shader::SLOT_FAULTS)
        {
            use super::loop_probe::{CAP_SLOTS, CAPS};
            let (phi, _) = self.counters[&to];
            let last = self.s.m.i32(self.iteration_limit() - 1);
            let capped = self.s.m.cmp(self.cur, pred::IUGE, phi, last);
            let stopping = self.begin_guarded(Some(capped));
            self.loop_probe_count(CAPS + tag % CAP_SLOTS);
            let id = self.s.m.i32(tag);
            self.loop_probe_store(CAPS + CAP_SLOTS + tag % CAP_SLOTS, id);
            self.end_guarded(stopping, &[]);
            self.tail[self.cur_ir] = Some(self.cur);
        }
        let c = self.cur;
        let next = self.count_up(to);
        let limit = self.s.m.i32(self.iteration_limit());
        let over = self.s.m.cmp(c, p, next, limit);
        self.s.m.tag(over, Tag::Counter);
        over
    }

    pub(super) fn loop_probe_count(&mut self, word: u32) -> V {
        let storage = self.s.root_uav_handle(super::shader::SLOT_FAULTS);
        let byte = self.s.m.i32(4 * (super::loop_probe::BASE + word));
        let add = self.s.m.i32(0);
        let undef = self.s.m.undef(self.s.t.i32);
        let one = self.s.m.i32(1);
        self.s.op(
            self.cur,
            "atomicBinOp.i32",
            Attr::NoUnwind,
            self.s.t.i32,
            78,
            &[storage, add, byte, undef, undef, one],
        )
    }

    pub(super) fn loop_probe_store(&mut self, word: u32, value: V) {
        let storage = self.s.root_uav_handle(super::shader::SLOT_FAULTS);
        let byte = self.s.m.i32(4 * (super::loop_probe::BASE + word));
        let undef = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        self.s.op(
            self.cur,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            self.s.t.void,
            140,
            &[
                storage, byte, undef, value, undef, undef, undef, mask, align,
            ],
        );
    }

    pub(super) fn loop_probe_store_at(&mut self, base: u32, index: V, stride: u32, within: u32, value: V) {
        let storage = self.s.root_uav_handle(super::shader::SLOT_FAULTS);
        let c = self.cur;
        let stride = self.s.m.i32(4 * stride);
        let start = self.s.m.i32(4 * (super::loop_probe::BASE + base + within));
        let byte = self.s.m.bin(c, Bin::Mul, index, stride);
        let byte = self.s.m.bin(c, Bin::Add, byte, start);
        let undef = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        self.s.op(
            c,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            self.s.t.void,
            140,
            &[
                storage, byte, undef, value, undef, undef, undef, mask, align,
            ],
        );
    }

    fn loop_probe_missing(&mut self, lo: V, hi: V) {
        use super::loop_probe::{FIRST, LAST, MISSING};
        let before = self.loop_probe_count(MISSING);
        self.loop_probe_store(LAST, lo);
        self.loop_probe_store(LAST + 1, hi);
        let zero = self.s.m.i32(0);
        let first = self.s.m.cmp(self.cur, pred::EQ, before, zero);
        let elected = self.begin_guarded(Some(first));
        self.loop_probe_store(FIRST, lo);
        self.loop_probe_store(FIRST + 1, hi);
        self.end_guarded(elected, &[]);
    }

    fn loop_probe_capped(&mut self, to: usize) {
        use super::loop_probe::{CAPPED, LOOPS};
        let nth = self.counters.keys().filter(|&&k| k < to).count() as u32;
        let (phi, _) = self.counters[&to];
        let last = self.s.m.i32(self.iteration_limit() - 1);
        let capped = self.s.m.cmp(self.cur, pred::IUGE, phi, last);
        let stopping = self.begin_guarded(Some(capped));
        self.loop_probe_count(CAPPED + nth.min(LOOPS - 1));
        self.end_guarded(stopping, &[]);
        self.tail[self.cur_ir] = Some(self.cur);
    }

    fn count_up(&mut self, to: usize) -> V {
        let c = self.cur;
        let (phi, _) = self.counters[&to];
        let one = self.s.m.i32(1);
        let next = self.s.m.bin(c, Bin::Add, phi, one);
        self.s.m.tag(phi, Tag::Counter);
        self.s.m.tag(next, Tag::Counter);
        self.counters
            .get_mut(&to)
            .expect("header")
            .1
            .push((next, c));
        next
    }

    fn iteration_limit(&self) -> u32 {
        // Per stage unless the switch names one: a loop that never meets its
        // exit (a count read from a buffer the host has not got yet, say)
        // runs to the limit in every lane. A million iterations a pixel
        // hung the GPU for seconds a draw until Windows reset it
        // (PS_Textured_Eight, 2026-11-24, run 12).
        // shortcut: a pixel loop past 128 iterations, a vertex or mesh loop
        // past 256 or a compute loop past 4,096 is cut short. (They were
        // 1,024, 4,096 and 65,536: the opening cutscene then lost the card
        // 14-25 frames in, in a minimap or shadow mesh draw; with every
        // loop cut at 64 it ran 90 frames. Raise them again once shaders
        // stop reading data that is not there yet.)
        match super::loop_limit() {
            LOOP_LIMIT if self.s.pixel => 1 << 7,
            LOOP_LIMIT if self.s.mesh.is_some() || self.s.threads.is_none() => 1 << 8,
            LOOP_LIMIT => 1 << 12,
            named => named,
        }
    }

    /// The block a lane stopped by [`LOOP_LIMIT`] leaves through.
    fn abort_block(&mut self) -> usize {
        if let Some(a) = self.abort {
            return a;
        }
        let a = self.s.m.new_block();
        if self.s.pixel {
            let t = self.s.m.bool(true);
            self.s
                .op(a, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
        }
        self.s.m.terminate(a, Term::Ret);
        self.abort = Some(a);
        a
    }

    /// The DXIL block a branch from IR block `from` to `to` goes to.
    fn edge(&mut self, from: usize, to: usize) -> usize {
        let target = self.block[to].expect("reachable");
        let preds = self.x.p.blocks[to]
            .preds
            .iter()
            .filter(|&&q| self.block[q].is_some())
            .count();
        // Back edges stay as they are: the exiting block is the latch.
        if preds < 2 || self.rpo[to] <= self.rpo[from] {
            return target;
        }
        let e = self.s.m.new_block();
        self.s.m.terminate(e, Term::Br(target));
        self.edges.insert((from, to), e);
        e
    }

    fn fill_phis(&mut self) -> Result<(), Stop> {
        let p = self.x.p;
        // Lane-mask joins first (what an edge brings may ask for more joins,
        // of masks and of numbers): each edge's mask as the structure
        // tracked it, a constant or a scalar-built one included.
        let st = self.x.st;
        while let Some((v, b, i)) = self.pending_masks.pop() {
            let phi = &p.blocks[b].phis[i];
            let offset = p.blocks[b].offset;
            let args = st
                .phi_masks
                .get(&phi.value)
                .ok_or_else(|| unsupported(offset, "a lane-mask join of an untracked mask"))?;
            let mut incoming = Vec::new();
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let x = match self.boolean(args[n], qb) {
                    Ok(x) => x,
                    // What an EXEC-less edge brings is ANDed away (`mask_edge_masked`).
                    Err(w)
                        if DEAD_DESCRIPTOR_WORDS.contains(&w) && self.mask_edge_masked(b, i, q) =>
                    {
                        self.s.m.bool(false)
                    }
                    Err(w) => return Err(unsupported(offset, w)),
                };
                incoming.push((x, qb));
            }
            self.s.m.set_phi(v, incoming);
        }
        // A join that only another join reads is read wherever that one is. Left
        // unmarked, a value without a DXIL form coming into it became zero without a
        // word (the looked-up tint of the material resolve programs, whose size
        // computation had no value, was zero in every lane that way).
        // shortcut: such joins are not marked: 40 programs that translate today
        // would stop by name (vehicle paint pixel shaders at "the first half of
        // an interpolation", foliage mesh shaders); until those are lowered
        // they keep drawing with that zero.
        static NO_DEAD_JOINS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let no_dead_joins = *NO_DEAD_JOINS.get_or_init(|| {
            crate::envs::var_os("VICTORY_DEAD_DESCRIPTOR_JOINS").is_some_and(|v| v == "0")
        });
        let mut retries: Vec<(Value, Why)> = Vec::new();
        for (v, b, i) in std::mem::take(&mut self.data_phis) {
            let phi = &p.blocks[b].phis[i];
            let bit = phi.reg == Reg::Scc;
            // A join of numbers with dead registers (`dead`): the paths that bring those
            // never read the result, so they bring zero. Not for a join that is itself a
            // lane mask (a ballot gives that one as data).
            let st = self.x.st;
            let numbers = !bit
                && !st.masks.contains_key(&phi.value)
                && !st.highs.contains_key(&phi.value)
                && phi
                    .args
                    .iter()
                    .any(|a| matches!(self.vals.get(a), Some(Val::I32(_))));
            let mut incoming = Vec::new();
            let mut failed = false;
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let arg = phi.args[n];
                if self.read_phis.contains(&phi.value) && !self.vals.contains_key(&arg) {
                    let _ = self.lazy_barycentric(arg);
                    // A root parameter nothing read before the join (user
                    // data is loaded on first use, in the entry block).
                    if !self.vals.contains_key(&arg)
                        && let Some(&(param, dword)) = self.params.get(&arg)
                    {
                        let val = self.user(param, dword);
                        self.vals.insert(arg, val);
                    }
                }
                let x = match (self.vals.get(&arg).copied(), bit) {
                    (Some(Val::I32(x)), false) | (Some(Val::Bit(x)), true) => x,
                    (Some(Val::Missing(_)) | None, false)
                        if numbers && self.dead(arg, &mut Vec::new()) =>
                    {
                        self.s.m.i32(0)
                    }
                    // A lane mask joined with numbers (a traversal that keeps its lanes' masks on
                    // a stack with its node numbers): the mask comes as the number it is, the
                    // ballot of its lanes where it is written.
                    (Some(Val::Missing(_)) | None, false)
                        if self.read_phis.contains(&phi.value)
                            && self.mask_data == MaskData::Console
                            && (st.masks.contains_key(&arg) || st.highs.contains_key(&arg)) =>
                    {
                        match self.mask_dword(arg) {
                            Ok(x) => x,
                            Err(why) => {
                                retries.push((phi.value, why));
                                failed = true;
                                break;
                            }
                        }
                    }
                    // SCC of a mask operation ("some lane is left") joined with a scalar test:
                    // the compiler branches around code that sets SCC and tests SCC after it,
                    // the skip bringing "no lane" along. As data it is "some lane of the wave
                    // has the bit" - right only if the wave took that skip together, as the
                    // console does: a lane that skipped alone would bring "some lane" where the
                    // console has the skipped code's SCC. So the branch must be one the wave
                    // takes together; else its region is named for `emit`'s retry to widen it.
                    (Some(Val::Missing(_)) | None, true)
                        if self.read_phis.contains(&phi.value)
                            && self.mask_data == MaskData::Console
                            && st.scc_some.contains_key(&arg) =>
                    {
                        let per_lane = !st.wide.contains(&q)
                            && matches!(st.exits[q], LaneExit::Branch { when, .. }
                                if !st.bools.support(when).iter().all(|a| matches!(a, Atom::Uniform(_))));
                        if per_lane {
                            for &other in p.blocks[b].preds.iter().filter(|&&o| o != q) {
                                need(other);
                            }
                            retries.push((phi.value, LANE_MASK));
                            failed = true;
                            break;
                        }
                        match self.scc_some(arg) {
                            Ok(x) => x,
                            Err(why) => {
                                retries.push((phi.value, why));
                                failed = true;
                                break;
                            }
                        }
                    }
                    (Some(Val::Bit(_)), false) if self.read_phis.contains(&phi.value) => {
                        retries.push((phi.value, "an SCC joined with SGPR values"));
                        failed = true;
                        break;
                    }
                    // A descriptor's address or format dword (no host value)
                    // joined with what the register holds on other paths:
                    // joins are per register, and the compiler reuses a
                    // register whose descriptor dword is dead (P.4: a lane
                    // mask on the paths that read the join, 470 programs).
                    // shortcut: 0 on that edge; a program that did read
                    // such a dword through the join reads 0.
                    // `VICTORY_DEAD_DESCRIPTOR_JOINS=0` refuses, as before.
                    (Some(Val::Missing(why)), false)
                        if self.read_phis.contains(&phi.value)
                            && DEAD_DESCRIPTOR_WORDS.contains(&why)
                            && !no_dead_joins =>
                    {
                        let proven =
                            self.edge_unread(phi.value, b, q) || self.descriptor_only(phi.value);
                        if !proven && !assume_dead_joins() {
                            retries.push((phi.value, why));
                            failed = true;
                            break;
                        }
                        // Assumed, not proven: the runtime marker, where asked.
                        if !proven {
                            let at = p.blocks[b]
                                .insts
                                .first()
                                .map_or(b as u32, |i| i.machine.offset as u32);
                            if crate::envs::var_os("VICTORY_WHY_DEAD").is_some() {
                                let readers: Vec<String> = p
                                    .blocks
                                    .iter()
                                    .flat_map(|bl| bl.insts.iter())
                                    .filter(|i| i.reads.iter().any(|r| r.1 == phi.value))
                                    .map(|i| format!("{:#x} {}", i.machine.offset, i.name()))
                                    .collect();
                                let def = self
                                    .def_block
                                    .get(&arg)
                                    .and_then(|&db| {
                                        p.blocks[db]
                                            .insts
                                            .iter()
                                            .find(|i| i.writes.iter().any(|w| w.1 == arg))
                                    })
                                    .map(|i| format!("{:#x} {}", i.machine.offset, i.name()));
                                let phi_def = self
                                    .phi_at
                                    .get(&arg)
                                    .map(|&(pb, _)| format!("a join in IR block {pb}"));
                                eprintln!(
                                    "WHY-DEAD reg {:?} into {at:#x} from IR pred {q}: {why}; arg made by {:?}; read by {readers:?}",
                                    phi.reg,
                                    def.or(phi_def)
                                );
                            }
                            self.dead_marker(qb, b, at);
                        }
                        self.s.m.i32(0)
                    }
                    (Some(Val::Missing(why)), _) if self.read_phis.contains(&phi.value) => {
                        retries.push((phi.value, why));
                        failed = true;
                        break;
                    }
                    _ if self.read_phis.contains(&phi.value) => {
                        retries.push((phi.value, "a join of mismatched values"));
                        failed = true;
                        break;
                    }
                    _ if bit => self.s.m.bool(false),
                    _ => self.s.m.i32(0),
                };
                incoming.push((x, qb));
            }
            if !failed && retries.is_empty() {
                self.s.m.set_phi(v, incoming);
            }
        }
        if !retries.is_empty() {
            return Err(Stop::Retry(retries));
        }
        for (phi, incoming) in std::mem::take(&mut self.counters).into_values() {
            self.s.m.set_phi(phi, incoming);
        }
        Ok(())
    }
}
