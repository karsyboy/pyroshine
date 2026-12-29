// Copyright (c) 2025 Hans-Kristian Arntzen
// SPDX-License-Identifier: MIT
#include "pyrowave_encoder.hpp"
#include "device.hpp"
#include "buffer.hpp"
#include "image.hpp"
#include "math.hpp"
#include "muglm/muglm_impl.hpp"
#include "muglm/matrix_helper.hpp"
#include "transforms.hpp"
#include "pyrowave_common.hpp"
#include <algorithm>
#include <cmath>

#ifdef PYROWAVE_DEBUG_MARKERS
#define PYROWAVE_BEGIN_REGION(cmd, name) (cmd).begin_region(name)
#define PYROWAVE_BEGIN_REGION_FMT(cmd, fmt, ...) \
	do \
	{ \
		char pyrowave_label_[128]; \
		snprintf(pyrowave_label_, sizeof(pyrowave_label_), fmt, __VA_ARGS__); \
		(cmd).begin_region(pyrowave_label_); \
	} while (0)
#define PYROWAVE_END_REGION(cmd) (cmd).end_region()
#else
#define PYROWAVE_BEGIN_REGION(cmd, name) ((void)0)
#define PYROWAVE_BEGIN_REGION_FMT(cmd, fmt, ...) ((void)0)
#define PYROWAVE_END_REGION(cmd) ((void)0)
#endif

namespace PyroWave
{
using namespace Granite;
using namespace Vulkan;

static constexpr int BlockSpaceSubdivision = 16;
static constexpr int NumRDOBuckets = 128;
static constexpr int RDOBucketOffset = 64;

static int compute_block_count_per_subdivision(int num_blocks)
{
	int per_subdivision = align(num_blocks, BlockSpaceSubdivision) / BlockSpaceSubdivision;
	per_subdivision = int(Util::next_pow2(per_subdivision));
	return per_subdivision;
}

struct QuantizerPushData
{
	ivec2 resolution;
	ivec2 resolution_8x8_blocks;
	vec2 inv_resolution;
	float input_layer;
	float quant_resolution;
	int32_t block_offset;
	int32_t block_stride;
	float rdo_distortion_scale;
	uint32_t block_count_8x8;
};

struct DWTQuantPushData
{
	vec4 quant_resolution;
	vec4 rdo_distortion_scale;
	ivec4 block_offset;
	ivec2 resolution;
	vec2 inv_resolution;
	ivec2 aligned_resolution;
	ivec2 level_resolution;
	ivec2 resolution_8x8_blocks;
	int32_t block_stride;
	uint32_t block_count_8x8;
};

static constexpr uint32_t MaxDispatchBands = 48;
static constexpr uint32_t MaxDispatchX = 65535;

struct AnalyzeBandInfo
{
	uvec4 wg_and_res8;
	ivec4 offsets;
};

struct PackingBandInfo
{
	uvec4 wg_and_res32;
	uvec4 res8_and_q;
	ivec4 offsets;
};

struct BlockPackingPushData
{
	uint32_t num_bands;
	uint32_t total_wgs;
	uint32_t dispatch_x;
	uint32_t sequence_count;
	uint32_t block_count_8x8;
};

struct AnalyzeRateControlPushData
{
	uint32_t num_bands;
	uint32_t total_wgs;
	uint32_t dispatch_x;
	uint32_t num_blocks_aligned;
	uint32_t block_index_shamt;
	uint32_t frame_tag;
	uint32_t block_count_8x8;
};

struct RDOperation
{
	int32_t quant;
	uint16_t block_offset;
	uint16_t block_saving;
};

struct Encoder::Impl final : public WaveletBuffers
{
	BufferHandle bucket_buffer, meta_buffer, block_stat_buffer, payload_data, quant_buffer;
	BufferHandle analyze_band_ubo, packing_band_ubo;
	uint32_t num_dispatch_bands = 0;
	uint32_t total_analyze_wgs = 0;
	uint32_t total_packing_wgs = 0;
	PackingBandInfo packing_bands_template[MaxDispatchBands] = {};

	bool encode(CommandBuffer &cmd, const ViewBuffers &views, const BitstreamBuffers &buffers);
	bool encode_rgb(CommandBuffer &cmd, const RGBInput &rgb, const BitstreamBuffers &buffers);
	bool encode_pre_transformed(CommandBuffer &cmd, const BitstreamBuffers &buffers, float quant_scale);
	bool encode_quant_and_coding(CommandBuffer &cmd, const BitstreamBuffers &buffers, float quant_scale);

	bool dwt(CommandBuffer &cmd, const ViewBuffers &views);
	bool dwt_quant(CommandBuffer &cmd, const ViewBuffers &views, float quant_scale);
	bool dwt_quant_rgb(CommandBuffer &cmd, const RGBInput &rgb, float quant_scale);
	bool quant(CommandBuffer &cmd, float quant_scale);
	bool analyze_rdo(CommandBuffer &cmd);
	bool resolve_rdo(CommandBuffer &cmd, size_t target_payload_size);
	bool block_packing(CommandBuffer &cmd, const BitstreamBuffers &buffers, float quant_scale);

	float get_noise_power_normalized_quant_resolution(int level, int component, int band) const;
	float get_quant_resolution(int level, int component, int band) const;
	float get_quant_rdo_distortion_scale(int level, int component, int band) const;

	void init_block_meta() override;

	size_t compute_num_packets(const void *meta, size_t packet_boundary, size_t padding_space) const;
	size_t compute_num_critical_packets(int bands, const void *meta, size_t packet_boundary, size_t padding_space) const;

	size_t packetize(Packet *packets, size_t packet_boundary, size_t padding_space,
	                 void *bitstream, size_t size,
	                 const void *mapped_meta, const void *mapped_bitstream) const;

	void report_stats(const void *mapped_meta, const void *mapped_bitstream) const;
	void analyze_alternative_packing(const void *mapped_meta, const void *mapped_bitstream) const;

	bool validate_bitstream(const uint32_t *bitstream_u32, const BitstreamPacket *meta, uint32_t block_index) const;

	size_t get_num_active_blocks(int bands) const;
	void compute_block_active_words(int bands, uint32_t *words, size_t word_count, const void *mapped_meta) const;

	uint32_t sequence_count = 0;
	uint32_t rdo_epoch = 0;
	bool bucket_buffer_cleared = false;
	void clear_encode_buffers(CommandBuffer &cmd);
};

float Encoder::Impl::get_quant_rdo_distortion_scale(int level, int component, int band) const
{
	// From my Linelet master thesis. Copy paste 11 years later, ah yes :D
	float horiz_midpoint = (band & 1) ? 0.75f : 0.25f;
	float vert_midpoint = (band & 2) ? 0.75f : 0.25f;

	// Normal PC monitors.
	constexpr float dpi = 96.0f;
	// Compromise between couch gaming and desktop.
	constexpr float viewing_distance = 1.0f;
	constexpr float cpd_nyquist = 0.34f * viewing_distance * dpi;

	float cpd = std::sqrt(horiz_midpoint * horiz_midpoint + vert_midpoint * vert_midpoint) *
	                  cpd_nyquist * std::exp2(-float(level));

	// Don't allow a situation where we're quantizing LL band hard.
	cpd = std::max(cpd, 8.0f);

	float csf = 2.6f * (0.0192f + 0.114f * cpd) * std::exp(-std::pow(0.114f * cpd, 1.1f));

	// Heavily discount chroma quality.
	if (component != 0 && level != DecompositionLevels - 1)
	{
		// Consider chroma a little more important if we're not subsampling.
		if (chroma == ChromaSubsampling::Chroma420)
			csf *= 0.6f;
	}

	// Due to filtering, distortion in lower bands will result in more noise power.
	// By scaling the distortion by this factor, we ensure uniform results.
	float resolution = get_noise_power_normalized_quant_resolution(level, component, band);
	float weighted_resolution = csf * resolution;

	// The distortion is scaled in terms of power, not amplitude.
	return weighted_resolution * weighted_resolution;
}

float Encoder::Impl::get_quant_resolution(int level, int component, int band) const
{
	// FP16 range is limited, and this is more than a good enough initial estimate.
	return std::min<float>(
			Configuration::get().get_precision() >= 1 ? 4096.0f : 512.0f,
			get_noise_power_normalized_quant_resolution(level, component, band));
}

float Encoder::Impl::get_noise_power_normalized_quant_resolution(int level, int component, int band) const
{
	// The initial quantization resolution aims for a flat spectrum with noise power normalization.
	// The low-pass gain for CDF 9/7 is 6 dB (1 bit). Every decomposition level subtracts 6 dB.

	// Maybe make this based on the max rate to have a decent initial estimate.
	int bits = Configuration::get().get_precision() >= 1 ? 8 : 6;

	if (band == 0)
		bits += 2;
	else if (band < 3)
		bits += 1;

	bits += level;

	// Chroma starts at level 1, subtract one bit.
	if (component != 0)
		bits--;

	return float(1 << bits);
}

void Encoder::Impl::init_block_meta()
{
	WaveletBuffers::init_block_meta();

	BufferCreateInfo info;
	info.domain = BufferDomain::Device;
	info.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;

	info.size = 15u * size_t(block_count_8x8) * sizeof(QuantStats);
	block_stat_buffer = device->create_buffer(info);
	device->set_name(*block_stat_buffer, "block-stat-buffer");

	info.size = block_count_8x8 * sizeof(BlockMeta);
	meta_buffer = device->create_buffer(info);
	device->set_name(*meta_buffer, "meta-buffer");

	// 4:4:4 has twice the coefficient samples of 4:2:0. The temporary
	// payload is written before rate control, so the final budget cannot
	// protect an undersized allocation. Promote before multiplying.
	info.size = VkDeviceSize(aligned_width) * aligned_height *
	            (chroma == ChromaSubsampling::Chroma444 ? 4 : 2);
	payload_data = device->create_buffer(info);
	device->set_name(*payload_data, "payload-data");

	info.size = block_count_32x32 * sizeof(uint32_t);
	quant_buffer = device->create_buffer(info);
	device->set_name(*quant_buffer, "quant-buffer");

	info.size = RDOBucketOffset;
	info.size += NumRDOBuckets * BlockSpaceSubdivision * sizeof(uint32_t);
	info.size += NumRDOBuckets * compute_block_count_per_subdivision(block_count_32x32) *
	             BlockSpaceSubdivision * sizeof(RDOperation);
	bucket_buffer = device->create_buffer(info);
	device->set_name(*bucket_buffer, "bucket-buffer");
	bucket_buffer_cleared = false;

	AnalyzeBandInfo analyze_bands[MaxDispatchBands] = {};
	num_dispatch_bands = 0;
	total_analyze_wgs = 0;
	total_packing_wgs = 0;

	for (int level = 0; level < DecompositionLevels; level++)
	{
		auto level_width = wavelet_img_high_res->get_width(level);
		auto level_height = wavelet_img_high_res->get_height(level);
		uint32_t res_32x = (level_width + 31) / 32;
		uint32_t res_32y = (level_height + 31) / 32;
		uint32_t res_8x = (level_width + 7) / 8;
		uint32_t res_8y = (level_height + 7) / 8;
		uint32_t pack_wg_x = (res_32x + 1) / 2;
		uint32_t pack_wg_y = (res_32y + 1) / 2;

		for (int component = 0; component < NumComponents; component++)
		{
			if (level == 0 && component != 0 && chroma == ChromaSubsampling::Chroma420)
				continue;

			for (int band = (level == DecompositionLevels - 1 ? 0 : 1); band < 4; band++)
			{
				assert(num_dispatch_bands < MaxDispatchBands);
				auto &meta = block_meta[component][level][band];
				total_analyze_wgs += res_32x * res_32y;
				analyze_bands[num_dispatch_bands].wg_and_res8 = uvec4(total_analyze_wgs, res_32x, res_8x, res_8y);
				analyze_bands[num_dispatch_bands].offsets = ivec4(
					meta.block_offset_8x8, meta.block_stride_8x8,
					meta.block_offset_32x32, meta.block_stride_32x32);

				total_packing_wgs += pack_wg_x * pack_wg_y;
				float quant_res = get_quant_resolution(level, component, band);
				packing_bands_template[num_dispatch_bands].wg_and_res32 = uvec4(total_packing_wgs, pack_wg_x, res_32x, res_32y);
				packing_bands_template[num_dispatch_bands].res8_and_q = uvec4(res_8x, res_8y, encode_quant(1.0f / quant_res), 0u);
				packing_bands_template[num_dispatch_bands].offsets = ivec4(
					meta.block_offset_32x32, meta.block_stride_32x32,
					meta.block_offset_8x8, meta.block_stride_8x8);

				num_dispatch_bands++;
			}
		}
	}

	BufferCreateInfo ubo_info = {};
	ubo_info.domain = BufferDomain::Device;
	ubo_info.usage = VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT;
	ubo_info.size = sizeof(analyze_bands);
	analyze_band_ubo = device->create_buffer(ubo_info, analyze_bands);
	device->set_name(*analyze_band_ubo, "analyze-band-ubo");

	ubo_info.size = sizeof(packing_bands_template);
	packing_band_ubo = device->create_buffer(ubo_info, packing_bands_template);
	device->set_name(*packing_band_ubo, "packing-band-ubo");
}

bool Encoder::Impl::block_packing(CommandBuffer &cmd, const BitstreamBuffers &buffers, float quant_scale)
{
	PYROWAVE_BEGIN_REGION(cmd, "DWT block packing");
	auto start_packing = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	cmd.set_program(shaders.block_packing);
	cmd.set_storage_buffer(0, 0, *buffers.bitstream.buffer, buffers.bitstream.offset, buffers.bitstream.size);
	cmd.set_storage_buffer(0, 1, *buffers.meta.buffer, buffers.meta.offset, buffers.meta.size);
	cmd.set_storage_buffer(0, 2, *meta_buffer);
	cmd.set_storage_buffer(0, 3, *payload_data);
	cmd.set_storage_buffer(0, 4, *block_stat_buffer);
	cmd.set_storage_buffer(0, 5, *quant_buffer);

	if (device->supports_subgroup_size_log2(true, 4, 6))
	{
		cmd.set_subgroup_size_log2(true, 4, 6);
	}
	else
	{
		LOGI("No compatible subgroup size config.\n");
		return false;
	}

	if (quant_scale < 0.0f)
	{
		cmd.set_uniform_buffer(0, 6, *packing_band_ubo);
	}
	else
	{
		auto *override_bands = cmd.allocate_typed_constant_data<PackingBandInfo>(0, 6, MaxDispatchBands);
		uint32_t q_code = encode_quant(1.0f / quant_scale);
		for (uint32_t i = 0; i < num_dispatch_bands; i++)
		{
			override_bands[i] = packing_bands_template[i];
			override_bands[i].res8_and_q.z = q_code;
		}
	}

	uint32_t dispatch_x = std::min(total_packing_wgs, MaxDispatchX);
	uint32_t dispatch_y = (total_packing_wgs + dispatch_x - 1u) / dispatch_x;
	BlockPackingPushData packing_push = {};
	packing_push.num_bands = num_dispatch_bands;
	packing_push.total_wgs = total_packing_wgs;
	packing_push.dispatch_x = dispatch_x;
	packing_push.sequence_count = sequence_count;
	packing_push.block_count_8x8 = uint32_t(block_count_8x8);
	cmd.push_constants(&packing_push, 0, sizeof(packing_push));
	cmd.dispatch(dispatch_x, dispatch_y, 1);

	auto end_packing = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_2_CLEAR_BIT | VK_PIPELINE_STAGE_2_COPY_BIT,
	            VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT | VK_ACCESS_2_TRANSFER_WRITE_BIT | VK_ACCESS_2_TRANSFER_READ_BIT);

	device->register_time_interval("GPU", std::move(start_packing), std::move(end_packing), "Packing");
	PYROWAVE_END_REGION(cmd);

	return true;
}

bool Encoder::Impl::resolve_rdo(CommandBuffer &cmd, size_t target_payload_size)
{
	PYROWAVE_BEGIN_REGION(cmd, "DWT resolve");

	auto start_resolve = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);

	if (target_payload_size >= sizeof(BitstreamSequenceHeader))
		target_payload_size -= sizeof(BitstreamSequenceHeader);

	cmd.set_specialization_constant_mask(1);

	if (device->supports_subgroup_size_log2(true, 6, 6))
	{
		cmd.set_specialization_constant(0, 64);
		cmd.set_subgroup_size_log2(true, 6, 6);
	}
	else if (device->supports_subgroup_size_log2(true, 4, 4))
	{
		cmd.set_specialization_constant(0, 16);
		cmd.set_subgroup_size_log2(true, 4, 4);
	}
	else if (device->supports_subgroup_size_log2(true, 5, 5))
	{
		cmd.set_specialization_constant(0, 32);
		cmd.set_subgroup_size_log2(true, 5, 5);
	}
	else
	{
		LOGI("No compatible subgroup size config.\n");
		return false;
	}

	cmd.set_program(shaders.resolve_rate_control);

	struct
	{
		uint32_t target_payload_size;
		uint32_t num_blocks_per_subdivision;
		uint32_t frame_tag;
	} push = {};

	push.target_payload_size = target_payload_size / sizeof(uint32_t);
	push.num_blocks_per_subdivision = compute_block_count_per_subdivision(block_count_32x32);
	push.frame_tag = rdo_epoch << 8u;
	cmd.push_constants(&push, 0, sizeof(push));
	cmd.set_storage_buffer(0, 0, *bucket_buffer);
	cmd.set_storage_buffer(0, 1, *quant_buffer);
	cmd.dispatch(NumRDOBuckets * BlockSpaceSubdivision, 1, 1);

	cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_READ_BIT);
	PYROWAVE_END_REGION(cmd);

	auto end_resolve = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	device->register_time_interval("GPU", std::move(start_resolve), std::move(end_resolve), "Resolve");
	cmd.set_specialization_constant_mask(0);
	return true;
}

bool Encoder::Impl::analyze_rdo(CommandBuffer &cmd)
{
	auto start_analyze = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	PYROWAVE_BEGIN_REGION(cmd, "DWT analyze");
	cmd.set_program(shaders.analyze_rate_control);
	cmd.set_storage_buffer(0, 0, *bucket_buffer);
	cmd.set_storage_buffer(0, 1, *block_stat_buffer);
	cmd.set_storage_buffer(0, 3, *meta_buffer);

	if (device->supports_subgroup_size_log2(true, 4, 6))
	{
		cmd.set_subgroup_size_log2(true, 4, 6);
	}
	else
	{
		LOGI("No compatible subgroup size config.\n");
		return false;
	}

	cmd.set_uniform_buffer(0, 2, *analyze_band_ubo);
	uint32_t dispatch_x = std::min(total_analyze_wgs, MaxDispatchX);
	uint32_t dispatch_y = (total_analyze_wgs + dispatch_x - 1u) / dispatch_x;
	AnalyzeRateControlPushData push = {};
	push.num_bands = num_dispatch_bands;
	push.total_wgs = total_analyze_wgs;
	push.dispatch_x = dispatch_x;
	push.num_blocks_aligned = compute_block_count_per_subdivision(block_count_32x32) * BlockSpaceSubdivision;
	push.block_index_shamt = Util::floor_log2(compute_block_count_per_subdivision(block_count_32x32));
	push.frame_tag = rdo_epoch << 8u;
	push.block_count_8x8 = uint32_t(block_count_8x8);
	cmd.push_constants(&push, 0, sizeof(push));
	cmd.dispatch(dispatch_x, dispatch_y, 1);

	cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_READ_BIT);

	cmd.set_program(shaders.analyze_rate_control_finalize);
	cmd.dispatch(1, 1, 1);

	cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_READ_BIT);

	PYROWAVE_END_REGION(cmd);
	auto end_analyze = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	device->register_time_interval("GPU", std::move(start_analyze), std::move(end_analyze), "Analyze");
	return true;
}

bool Encoder::Impl::quant(CommandBuffer &cmd, float quant_scale)
{
	auto start_quant = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	PYROWAVE_BEGIN_REGION(cmd, "DWT quantize");
	cmd.set_program(shaders.wavelet_quant);

	cmd.set_specialization_constant_mask(0);
	if (device->supports_subgroup_size_log2(true, 3, 7))
	{
		cmd.set_subgroup_size_log2(true, 3, 7);
	}
	else
	{
		LOGI("No compatible subgroup size config.\n");
		return false;
	}

	// Quantize
	for (int level = 0; level < DecompositionLevels; level++)
	{
		for (int component = 0; component < NumComponents; component++)
		{
			// Ignore top-level CbCr when doing 420 subsampling.
			if (level == 0 && component != 0 && chroma == ChromaSubsampling::Chroma420)
				continue;

			QuantizerPushData push = {};

			PYROWAVE_BEGIN_REGION_FMT(cmd, "DWT quant, level %d, component %d", level, component);

			for (int band = (level == DecompositionLevels - 1 ? 0 : 1); band < 4; band++)
			{
				float quant_res = quant_scale < 0.0f ? get_quant_resolution(level, component, band) : quant_scale;

				push.resolution.x = wavelet_img_high_res->get_width(level);
				push.resolution.y = wavelet_img_high_res->get_height(level);
				push.resolution_8x8_blocks.x = (push.resolution.x + 7) / 8;
				push.resolution_8x8_blocks.y = (push.resolution.y + 7) / 8;
				push.inv_resolution.x = 1.0f / float(push.resolution.x);
				push.inv_resolution.y = 1.0f / float(push.resolution.y);
				push.input_layer = float(band);
				push.quant_resolution = 1.0f / decode_quant(encode_quant(1.0f / quant_res));
				push.rdo_distortion_scale = get_quant_rdo_distortion_scale(level, component, band) * (1.0f / 256.0f);

				int blocks_x = (push.resolution.x + 31) / 32;
				int blocks_y = (push.resolution.y + 31) / 32;

				push.block_offset = block_meta[component][level][band].block_offset_8x8;
				push.block_stride = block_meta[component][level][band].block_stride_8x8;
				push.block_count_8x8 = uint32_t(block_count_8x8);

				cmd.push_constants(&push, 0, sizeof(push));

				cmd.set_texture(0, 0, *component_layer_views[component][level], *border_sampler);
				cmd.set_storage_buffer(0, 1, *meta_buffer);
				cmd.set_storage_buffer(0, 2, *block_stat_buffer);
				cmd.set_storage_buffer(0, 3, *payload_data);

				cmd.dispatch(blocks_x, blocks_y, 1);
			}

			PYROWAVE_END_REGION(cmd);
		}
	}

	PYROWAVE_END_REGION(cmd);
	cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_READ_BIT);

	auto end_quant = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	device->register_time_interval("GPU", std::move(start_quant), std::move(end_quant), "Quant");
	return true;
}

bool Encoder::Impl::dwt(CommandBuffer &cmd, const ViewBuffers &views)
{
	struct Push
	{
		uvec2 resolution;
		vec2 inv_resolution;
		uvec2 aligned_resolution;
	} push = {};

	// Forward transforms.
	cmd.set_program(shaders.dwt[Configuration::get().get_precision()]);

	// Only need simple 2-lane swaps.
	cmd.set_subgroup_size_log2(true, 2, 7);
	cmd.set_specialization_constant_mask(3);
	cmd.set_specialization_constant(0, false);
	cmd.set_specialization_constant(1, 1.0f);

	auto start_dwt = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);

	for (int output_level = 0; output_level < DecompositionLevels; output_level++)
	{
		if (output_level > 0)
		{
			push.resolution = uvec2(component_ll_views[0][output_level - 1]->get_view_width(),
			                        component_ll_views[0][output_level - 1]->get_view_height());
			push.aligned_resolution = push.resolution;
		}
		else
		{
			push.resolution = uvec2(views.planes[0]->get_view_width(), views.planes[0]->get_view_height());
			push.aligned_resolution.x = aligned_width;
			push.aligned_resolution.y = aligned_height;
		}

		push.inv_resolution.x = 1.0f / float(push.resolution.x);
		push.inv_resolution.y = 1.0f / float(push.resolution.y);
		cmd.push_constants(&push, 0, sizeof(push));

		if (output_level == 0)
		{
			cmd.set_specialization_constant(0, true);
			cmd.set_specialization_constant(1, views.range_scale);

			if (chroma == ChromaSubsampling::Chroma444)
			{
				for (int c = 0; c < NumComponents; c++)
				{
					PYROWAVE_BEGIN_REGION_FMT(cmd, "DWT level 0, component %u", c);
					cmd.set_texture(0, 0, *views.planes[c], *mirror_repeat_sampler);
					cmd.set_storage_texture(0, 1, *component_layer_views[c][output_level]);
					cmd.dispatch((push.aligned_resolution.x + 31) / 32, (push.aligned_resolution.y + 31) / 32, 1);
					PYROWAVE_END_REGION(cmd);
				}
			}
			else
			{
				cmd.set_texture(0, 0, *views.planes[0], *mirror_repeat_sampler);
				cmd.set_storage_texture(0, 1, *component_layer_views[0][output_level]);
				PYROWAVE_BEGIN_REGION(cmd, "DWT level 0 Y");
				cmd.dispatch((push.aligned_resolution.x + 31) / 32, (push.aligned_resolution.y + 31) / 32, 1);
				PYROWAVE_END_REGION(cmd);
			}
		}
		else
		{
			for (int c = 0; c < NumComponents; c++)
			{
				if (chroma == ChromaSubsampling::Chroma420 && c != 0 && output_level == 1)
				{
					push.resolution = uvec2(views.planes[c]->get_view_width(), views.planes[c]->get_view_height());
					push.aligned_resolution.x = aligned_width >> output_level;
					push.aligned_resolution.y = aligned_height >> output_level;
					push.inv_resolution.x = 1.0f / float(push.resolution.x);
					push.inv_resolution.y = 1.0f / float(push.resolution.y);
					cmd.push_constants(&push, 0, sizeof(push));
					cmd.set_texture(0, 0, *views.planes[c], *mirror_repeat_sampler);
					cmd.set_specialization_constant(0, true);
					cmd.set_specialization_constant(1, views.range_scale);
				}
				else
				{
					cmd.set_texture(0, 0, *component_ll_views[c][output_level - 1], *mirror_repeat_sampler);
				}

				cmd.set_storage_texture(0, 1, *component_layer_views[c][output_level]);

				PYROWAVE_BEGIN_REGION_FMT(cmd, "DWT level %u, component %u", output_level, c);
				cmd.dispatch((push.aligned_resolution.x + 31) / 32, (push.aligned_resolution.y + 31) / 32, 1);
				PYROWAVE_END_REGION(cmd);
			}
		}

		cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
		            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);

		cmd.set_specialization_constant(0, false);
		cmd.set_specialization_constant(1, 1.0f);
	}

	auto end_dwt = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	device->register_time_interval("GPU", std::move(start_dwt), std::move(end_dwt), "DWT");
	cmd.set_specialization_constant_mask(0);
	return true;
}
bool Encoder::Impl::dwt_quant(CommandBuffer &cmd, const ViewBuffers &views, float quant_scale)
{
	if (!device->supports_subgroup_size_log2(true, 3, 7))
	{
		LOGI("No compatible subgroup size config.\n");
		return false;
	}

	cmd.set_program(shaders.dwt_quant[Configuration::get().get_precision()]);
	cmd.set_subgroup_size_log2(true, 3, 7);
	cmd.set_storage_buffer(0, 2, *meta_buffer);
	cmd.set_storage_buffer(0, 3, *block_stat_buffer);
	cmd.set_storage_buffer(0, 4, *payload_data);
	cmd.set_specialization_constant_mask(0xf);
	cmd.set_specialization_constant(0, false);
	cmd.set_specialization_constant(1, 1.0f);
	cmd.set_specialization_constant(2, false);
	cmd.set_specialization_constant(3, false);

	auto start_dwt = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);

	for (int output_level = 0; output_level < DecompositionLevels; output_level++)
	{
		const bool is_coarsest = output_level == DecompositionLevels - 1;
		const uint32_t level_width = get_level_width(output_level);
		const uint32_t level_height = get_level_height(output_level);
		cmd.set_specialization_constant(2, is_coarsest);

		for (int c = 0; c < NumComponents; c++)
		{
			if (output_level == 0 && chroma == ChromaSubsampling::Chroma420 && c != 0)
				continue;

			DWTQuantPushData push = {};
			push.level_resolution = ivec2(int(level_width), int(level_height));
			push.resolution_8x8_blocks = ivec2(int((level_width + 7) / 8), int((level_height + 7) / 8));
			push.block_stride = block_meta[c][output_level][1].block_stride_8x8;
			push.block_count_8x8 = uint32_t(block_count_8x8);

			for (int band = (is_coarsest ? 0 : 1); band < 4; band++)
			{
				float quant_res = quant_scale < 0.0f ? get_quant_resolution(output_level, c, band) : quant_scale;
				push.quant_resolution[band] = 1.0f / decode_quant(encode_quant(1.0f / quant_res));
				push.rdo_distortion_scale[band] = get_quant_rdo_distortion_scale(output_level, c, band) * (1.0f / 256.0f);
				push.block_offset[band] = block_meta[c][output_level][band].block_offset_8x8;
			}

			const bool is_plane_input =
				(output_level == 0) ||
				(output_level == 1 && chroma == ChromaSubsampling::Chroma420 && c != 0);

			if (is_plane_input)
			{
				push.resolution = ivec2(int(views.planes[c]->get_view_width()),
				                        int(views.planes[c]->get_view_height()));
				push.aligned_resolution = ivec2(aligned_width >> output_level,
				                                aligned_height >> output_level);
				cmd.set_texture(0, 0, *views.planes[c], *mirror_repeat_sampler);
				cmd.set_specialization_constant(0, true);
				cmd.set_specialization_constant(1, views.range_scale);
			}
			else
			{
				push.resolution = ivec2(int(component_ll_views[c][output_level - 1]->get_view_width()),
				                        int(component_ll_views[c][output_level - 1]->get_view_height()));
				push.aligned_resolution = push.resolution;
				cmd.set_texture(0, 0, *component_ll_views[c][output_level - 1], *mirror_repeat_sampler);
				cmd.set_specialization_constant(0, false);
				cmd.set_specialization_constant(1, 1.0f);
			}

			push.inv_resolution.x = 1.0f / float(push.resolution.x);
			push.inv_resolution.y = 1.0f / float(push.resolution.y);
			cmd.push_constants(&push, 0, sizeof(push));

			cmd.set_storage_texture(0, 1, *component_ll_views[c][output_level]);

			PYROWAVE_BEGIN_REGION_FMT(cmd, "DWT+Quant level %u, component %u", output_level, c);
			cmd.dispatch((push.aligned_resolution.x + 31) / 32, (push.aligned_resolution.y + 31) / 32, 1);
			PYROWAVE_END_REGION(cmd);
		}

		if (!is_coarsest)
		{
			cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
			            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
		}
		else
		{
			cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
			            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_READ_BIT);
		}
	}

	auto end_dwt = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	device->register_time_interval("GPU", std::move(start_dwt), std::move(end_dwt), "DWT");
	cmd.set_specialization_constant_mask(0);
	return true;
}

bool Encoder::Impl::dwt_quant_rgb(CommandBuffer &cmd, const RGBInput &rgb, float quant_scale)
{
	if (!device->supports_subgroup_size_log2(true, 3, 7))
	{
		LOGI("No compatible subgroup size config.\n");
		return false;
	}

	enum
	{
		RGB_CONTROL_CHROMA_SUBSAMPLE_BIT = 1 << 0,
		RGB_CONTROL_PRIMARY_CONVERSION_BIT = 1 << 1,
		RGB_CONTROL_DITHER_BIT = 1 << 2,
		RGB_CONTROL_OVERLAY_BIT = 1 << 3,
		RGB_CONTROL_QUANTIZE_8BIT_BIT = 1 << 4,
		RGB_CONTROL_RANGE_SCALE_BIT = 1 << 5
	};

	enum
	{
		RGB_TRANSFER_IDENTITY = 0,
		RGB_TRANSFER_SRGB = 1,
		RGB_TRANSFER_PQ = 2,
	RGB_TRANSFER_BT709 = 3,
	RGB_TRANSFER_HLG = 4
	};

	struct DWTQuantRGBUBO
	{
		vec4 gamma_space_transform[3];
		vec4 primary_transform[3];
		vec4 quant_resolution;
		vec4 rdo_distortion_scale;
		ivec4 block_offset;
		ivec4 overlay_rect[2];
		ivec2 resolution;
		ivec2 aligned_resolution;
		ivec2 level_resolution;
		ivec2 resolution_8x8_blocks;
		ivec2 crop_offset;
		vec2 overlay_opacity;
		uvec2 overlay_opaque;
		int32_t block_stride;
		float dither_strength;
		float range_scale;
		uint32_t block_count_8x8;
	};

	uint32_t flags = 0;
	uint32_t eotf = RGB_TRANSFER_IDENTITY;
	uint32_t oetf = RGB_TRANSFER_IDENTITY;

	switch (rgb.input_color_space)
	{
	case VK_COLOR_SPACE_SRGB_NONLINEAR_KHR:
		if (!format_is_srgb(rgb.input->get_format()))
			eotf = RGB_TRANSFER_SRGB;
		break;
	case VK_COLOR_SPACE_HDR10_ST2084_EXT:
		eotf = RGB_TRANSFER_PQ;
		break;
	default:
		break;
	}

	switch (rgb.output_color_space)
	{
	case VK_COLOR_SPACE_BT709_NONLINEAR_EXT:
		oetf = RGB_TRANSFER_BT709;
		break;
	case VK_COLOR_SPACE_HDR10_HLG_EXT:
		oetf = RGB_TRANSFER_HLG;
		break;
	case VK_COLOR_SPACE_SRGB_NONLINEAR_KHR:
		oetf = RGB_TRANSFER_SRGB;
		break;
	case VK_COLOR_SPACE_HDR10_ST2084_EXT:
		oetf = RGB_TRANSFER_PQ;
		break;
	default:
		break;
	}

	if (oetf == eotf)
	{
		eotf = RGB_TRANSFER_IDENTITY;
		oetf = RGB_TRANSFER_IDENTITY;
	}

	if (rgb.input_color_space != rgb.output_color_space)
		flags |= RGB_CONTROL_PRIMARY_CONVERSION_BIT;
	if (chroma == ChromaSubsampling::Chroma420)
		flags |= RGB_CONTROL_CHROMA_SUBSAMPLE_BIT;
	if (rgb.range_scale != 1.0f)
		flags |= RGB_CONTROL_RANGE_SCALE_BIT;

	float dither_strength = 0.0f;
	if (rgb.intermediate_plane_format == VK_FORMAT_R8_UNORM)
	{
		flags |= RGB_CONTROL_QUANTIZE_8BIT_BIT;
		if (!rgb.skip_dither)
		{
			flags |= RGB_CONTROL_DITHER_BIT;
			dither_strength = 1.0f / 255.0f;
		}
	}

	ivec4 overlay_rect[2] = {};
	vec2 overlay_opacity = vec2(0.0f);
	uvec2 overlay_opaque = uvec2(0u);
	for (unsigned i = 0; i < 2; i++)
	{
		if (!rgb.overlays[i].view)
			continue;
		flags |= RGB_CONTROL_OVERLAY_BIT;
		overlay_rect[i] = ivec4(rgb.overlays[i].offset.x, rgb.overlays[i].offset.y,
		                        int(rgb.overlays[i].view->get_view_width()),
		                        int(rgb.overlays[i].view->get_view_height()));
		overlay_opacity[i] = rgb.overlays[i].opacity;
		overlay_opaque[i] = rgb.overlays[i].opaque ? 1u : 0u;
	}

	auto start_dwt = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);

	// Level 0: fused 1:1 RGB -> YCbCr -> DWT L0 -> Quant HL0/LH0/HH0 + LL0 for Y.
	// Cb/Cr are written to planes: half resolution in 4:2:0, full resolution in 4:4:4.
	cmd.set_program(shaders.dwt_quant_rgb[Configuration::get().get_precision()]);
	cmd.set_subgroup_size_log2(true, 3, 7);
	cmd.set_specialization_constant_mask(0xf);
	cmd.set_specialization_constant(0, flags);
	cmd.set_specialization_constant(1, eotf);
	cmd.set_specialization_constant(2, oetf);
	cmd.set_specialization_constant(3, false);

	cmd.set_texture(0, 0, *rgb.input);
	cmd.set_storage_texture(0, 1, *component_ll_views[0][0]);
	cmd.set_storage_buffer(0, 2, *meta_buffer);
	cmd.set_storage_buffer(0, 3, *block_stat_buffer);
	cmd.set_storage_buffer(0, 4, *payload_data);
	cmd.set_unorm_storage_texture(0, 5, *rgb.chroma_views[0]);
	cmd.set_unorm_storage_texture(0, 6, *rgb.chroma_views[1]);
	cmd.set_texture(0, 7, rgb.overlays[0].view ? *rgb.overlays[0].view : *rgb.input);
	cmd.set_texture(0, 8, rgb.overlays[1].view ? *rgb.overlays[1].view : *rgb.input);

	auto *ubo = cmd.allocate_typed_constant_data<DWTQuantRGBUBO>(0, 9, 1);
	*ubo = {};

	vec3 cr_row, y_row, cb_row;
	if ((rgb.output_color_space == VK_COLOR_SPACE_HDR10_ST2084_EXT || rgb.output_color_space == VK_COLOR_SPACE_HDR10_HLG_EXT))
	{
		cr_row = vec3(0.5f, -0.459786f, -0.0402143f);
		y_row = vec3(0.2627f, 0.678f, 0.0593f);
		cb_row = vec3(-0.13963f, -0.36037f, 0.5f);
	}
	else
	{
		cr_row = vec3(0.5f, -0.454153f, -0.0458471f);
		y_row = vec3(0.2126f, 0.7152f, 0.0722f);
		cb_row = vec3(-0.114572f, -0.385428f, 0.5f);
	}

	float luma_scale = 1.0f, luma_offset = 0.0f, chroma_scale = 1.0f;
	if (rgb.ycbcr_range == VK_SAMPLER_YCBCR_RANGE_ITU_NARROW)
	{
		float code_unit = float(1u << (rgb.ycbcr_range_bit_depth - 8u)) /
		                  float((1u << rgb.ycbcr_range_bit_depth) - 1u);
		luma_scale = 219.0f * code_unit;
		luma_offset = 16.0f * code_unit;
		chroma_scale = 224.0f * code_unit;
	}

	ubo->gamma_space_transform[0] = vec4(cr_row * chroma_scale, rgb.ycbcr_chroma_midpoint);
	ubo->gamma_space_transform[1] = vec4(y_row * luma_scale, luma_offset);
	ubo->gamma_space_transform[2] = vec4(cb_row * chroma_scale, rgb.ycbcr_chroma_midpoint);

	if (rgb.input_color_space != rgb.output_color_space)
	{
		const Primaries bt709 = {
			{ 0.640f, 0.330f },
			{ 0.300f, 0.600f },
			{ 0.150f, 0.060f },
			{ 0.3127f, 0.3290f },
		};
		const Primaries bt2020 = {
			{ 0.708f, 0.292f },
			{ 0.170f, 0.797f },
			{ 0.131f, 0.046f },
			{ 0.3127f, 0.3290f },
		};

		auto &output_primaries = (rgb.output_color_space == VK_COLOR_SPACE_HDR10_ST2084_EXT || rgb.output_color_space == VK_COLOR_SPACE_HDR10_HLG_EXT) ? bt2020 : bt709;
		auto &input_primaries = rgb.input_color_space == VK_COLOR_SPACE_HDR10_ST2084_EXT ? bt2020 : bt709;
		mat3 conv = inverse(compute_xyz_matrix(output_primaries)) * compute_xyz_matrix(input_primaries);

		float sdr_scale = 1.0f;
		if (rgb.input_color_space == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR)
			sdr_scale = 203.0f;
		else if (rgb.input_color_space == VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT)
			sdr_scale = 80.0f;

		if (rgb.output_color_space == VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT)
			sdr_scale /= 80.0f;
		else if (rgb.output_color_space == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR ||
		         rgb.output_color_space == VK_COLOR_SPACE_BT709_NONLINEAR_EXT)
			sdr_scale /= 203.0f;

		ubo->primary_transform[0] = vec4(sdr_scale * conv[0], 0.0f);
		ubo->primary_transform[1] = vec4(sdr_scale * conv[1], 0.0f);
		ubo->primary_transform[2] = vec4(sdr_scale * conv[2], 0.0f);
	}

	const uint32_t l0_width = get_level_width(0);
	const uint32_t l0_height = get_level_height(0);
	ubo->resolution = ivec2(width, height);
	ubo->aligned_resolution = ivec2(aligned_width, aligned_height);
	ubo->level_resolution = ivec2(int(l0_width), int(l0_height));
	ubo->resolution_8x8_blocks = ivec2(int((l0_width + 7) / 8), int((l0_height + 7) / 8));
	ubo->crop_offset = ivec2(rgb.crop_offset.x, rgb.crop_offset.y);
	ubo->overlay_rect[0] = overlay_rect[0];
	ubo->overlay_rect[1] = overlay_rect[1];
	ubo->overlay_opacity = overlay_opacity;
	ubo->overlay_opaque = overlay_opaque;
	ubo->block_stride = block_meta[0][0][1].block_stride_8x8;
	ubo->dither_strength = dither_strength;
	ubo->range_scale = rgb.range_scale;
	ubo->block_count_8x8 = uint32_t(block_count_8x8);

	for (int band = 1; band < 4; band++)
	{
		float quant_res = quant_scale < 0.0f ? get_quant_resolution(0, 0, band) : quant_scale;
		ubo->quant_resolution[band] = 1.0f / decode_quant(encode_quant(1.0f / quant_res));
		ubo->rdo_distortion_scale[band] = get_quant_rdo_distortion_scale(0, 0, band) * (1.0f / 256.0f);
		ubo->block_offset[band] = block_meta[0][0][band].block_offset_8x8;
	}

	PYROWAVE_BEGIN_REGION(cmd, "DWT+Quant level 0 Y (RGB fused)");
	cmd.dispatch((aligned_width + 31) / 32, (aligned_height + 31) / 32, 1);
	PYROWAVE_END_REGION(cmd);

	// Transition written chroma planes for sampling and synchronize LL0.
	for (int i = 0; i < 2; i++)
	{
		cmd.image_barrier(*rgb.chroma_images[i],
		                  VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_READ_ONLY_OPTIMAL,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
	}
	cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);

	// Remaining passes use standard dwt_quant.
	cmd.set_program(shaders.dwt_quant[Configuration::get().get_precision()]);
	cmd.set_subgroup_size_log2(true, 3, 7);
	cmd.set_storage_buffer(0, 2, *meta_buffer);
	cmd.set_storage_buffer(0, 3, *block_stat_buffer);
	cmd.set_storage_buffer(0, 4, *payload_data);
	cmd.set_specialization_constant_mask(0xf);
	cmd.set_specialization_constant(3, false);

	// For 4:4:4, Cb and Cr also need Level 0 DWT+Quant from chroma_views[0..1].
	// Separate passes are faster than fusing them into the RGB pass on every GPU
	// measured (RX 9070 XT, RTX 3080, UHD 730): the fused shader needed three
	// times the shared memory and more registers.
	if (chroma == ChromaSubsampling::Chroma444)
	{
		cmd.set_specialization_constant(2, false);
		for (int c = 1; c < NumComponents; c++)
		{
			DWTQuantPushData push = {};
			push.level_resolution = ivec2(int(l0_width), int(l0_height));
			push.resolution_8x8_blocks = ivec2(int((l0_width + 7) / 8), int((l0_height + 7) / 8));
			push.block_stride = block_meta[c][0][1].block_stride_8x8;
			push.block_count_8x8 = uint32_t(block_count_8x8);
			for (int band = 1; band < 4; band++)
			{
				float quant_res = quant_scale < 0.0f ? get_quant_resolution(0, c, band) : quant_scale;
				push.quant_resolution[band] = 1.0f / decode_quant(encode_quant(1.0f / quant_res));
				push.rdo_distortion_scale[band] = get_quant_rdo_distortion_scale(0, c, band) * (1.0f / 256.0f);
				push.block_offset[band] = block_meta[c][0][band].block_offset_8x8;
			}
			push.resolution = ivec2(int(rgb.chroma_views[c - 1]->get_view_width()),
			                        int(rgb.chroma_views[c - 1]->get_view_height()));
			push.aligned_resolution = ivec2(aligned_width, aligned_height);
			push.inv_resolution = vec2(1.0f / float(push.resolution.x), 1.0f / float(push.resolution.y));
			cmd.set_texture(0, 0, *rgb.chroma_views[c - 1], *mirror_repeat_sampler);
			cmd.set_specialization_constant(0, true);
			cmd.set_specialization_constant(1, rgb.range_scale);
			cmd.push_constants(&push, 0, sizeof(push));
			cmd.set_storage_texture(0, 1, *component_ll_views[c][0]);

			PYROWAVE_BEGIN_REGION_FMT(cmd, "DWT+Quant level 0, component %u", c);
			cmd.dispatch((push.aligned_resolution.x + 31) / 32, (push.aligned_resolution.y + 31) / 32, 1);
			PYROWAVE_END_REGION(cmd);
		}
		cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
		            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
	}

	// Levels 1..DecompositionLevels-1.
	for (int output_level = 1; output_level < DecompositionLevels; output_level++)
	{
		const bool is_coarsest = output_level == DecompositionLevels - 1;
		const uint32_t level_width = get_level_width(output_level);
		const uint32_t level_height = get_level_height(output_level);
		cmd.set_specialization_constant(2, is_coarsest);

		for (int c = 0; c < NumComponents; c++)
		{
			DWTQuantPushData push = {};
			push.level_resolution = ivec2(int(level_width), int(level_height));
			push.resolution_8x8_blocks = ivec2(int((level_width + 7) / 8), int((level_height + 7) / 8));
			push.block_stride = block_meta[c][output_level][1].block_stride_8x8;
			push.block_count_8x8 = uint32_t(block_count_8x8);

			for (int band = (is_coarsest ? 0 : 1); band < 4; band++)
			{
				float quant_res = quant_scale < 0.0f ? get_quant_resolution(output_level, c, band) : quant_scale;
				push.quant_resolution[band] = 1.0f / decode_quant(encode_quant(1.0f / quant_res));
				push.rdo_distortion_scale[band] = get_quant_rdo_distortion_scale(output_level, c, band) * (1.0f / 256.0f);
				push.block_offset[band] = block_meta[c][output_level][band].block_offset_8x8;
			}

			const bool is_chroma_plane_input =
				(output_level == 1 && chroma == ChromaSubsampling::Chroma420 && c != 0);

			if (is_chroma_plane_input)
			{
				push.resolution = ivec2(int(rgb.chroma_views[c - 1]->get_view_width()),
				                        int(rgb.chroma_views[c - 1]->get_view_height()));
				push.aligned_resolution = ivec2(aligned_width >> output_level,
				                                aligned_height >> output_level);
				cmd.set_texture(0, 0, *rgb.chroma_views[c - 1], *mirror_repeat_sampler);
				cmd.set_specialization_constant(0, true);
				cmd.set_specialization_constant(1, rgb.range_scale);
			}
			else
			{
				push.resolution = ivec2(int(component_ll_views[c][output_level - 1]->get_view_width()),
				                        int(component_ll_views[c][output_level - 1]->get_view_height()));
				push.aligned_resolution = push.resolution;
				cmd.set_texture(0, 0, *component_ll_views[c][output_level - 1], *mirror_repeat_sampler);
				cmd.set_specialization_constant(0, false);
				cmd.set_specialization_constant(1, 1.0f);
			}

			push.inv_resolution.x = 1.0f / float(push.resolution.x);
			push.inv_resolution.y = 1.0f / float(push.resolution.y);
			cmd.push_constants(&push, 0, sizeof(push));
			cmd.set_storage_texture(0, 1, *component_ll_views[c][output_level]);

			PYROWAVE_BEGIN_REGION_FMT(cmd, "DWT+Quant level %u, component %u", output_level, c);
			cmd.dispatch((push.aligned_resolution.x + 31) / 32, (push.aligned_resolution.y + 31) / 32, 1);
			PYROWAVE_END_REGION(cmd);
		}

		if (!is_coarsest)
		{
			cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
			            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_SAMPLED_READ_BIT);
		}
		else
		{
			cmd.barrier(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
			            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_READ_BIT);
		}
	}

	auto end_dwt = cmd.write_timestamp(VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
	device->register_time_interval("GPU", std::move(start_dwt), std::move(end_dwt), "DWT");
	cmd.set_specialization_constant_mask(0);
	return true;
}

size_t Encoder::Impl::compute_num_critical_packets(int bands, const void *meta_, size_t packet_boundary, size_t padding_size) const
{
	auto *meta = static_cast<const BitstreamPacket *>(meta_);
	size_t num_packets = 0;
	size_t size_in_packet = 0;

	size_in_packet += sizeof(BitstreamSequenceHeader);

	int block_count = bands >= 0 ? int(get_num_active_blocks(bands)) : block_count_32x32;

	for (int i = 0; i < block_count; i++)
	{
		size_t packet_size = meta[i].num_words * sizeof(uint32_t);
		if (!packet_size)
			continue;

		if (size_in_packet + packet_size + padding_size > packet_boundary)
		{
			size_in_packet = 0;
			padding_size = 0;
			num_packets++;
		}

		size_in_packet += packet_size;
	}

	if (size_in_packet)
		num_packets++;

	return num_packets;
}

size_t Encoder::Impl::compute_num_packets(const void *meta, size_t packet_boundary, size_t padding_size) const
{
	return compute_num_critical_packets(-1, meta, packet_boundary, padding_size);
}

#if 0
static int max_magnitude(const int (&values)[64][64], int off_x, int off_y, int w, int h)
{
	int max_magnitude = 0;
	for (int y = 0; y < h; y++)
		for (int x = 0; x < w; x++)
			max_magnitude = std::max<int>(max_magnitude, std::abs(values[off_y + y][off_x + x]));
	return max_magnitude;
}

static int num_significant_values(const int (&values)[64][64], int off_x, int off_y, int w, int h)
{
	int num_significant = 0;
	for (int y = 0; y < h; y++)
		for (int x = 0; x < w; x++)
			if (values[off_y + y][off_x + x] != 0)
				num_significant++;
	return num_significant;
}

static bool has_significant_value(const int (&values)[64][64], int off_x, int off_y, int w, int h)
{
	return max_magnitude(values, off_x, off_y, w, h) != 0;
}

template <int PacketBlockWidth, int PacketBlockHeight, int SubBlockWidth, int SubBlockHeight>
static int analyze_cost(const int (&values)[64][64])
{
	int cost = 0;

	for (int y = 0; y < 64; y += PacketBlockHeight)
		for (int x = 0; x < 64; x += PacketBlockWidth)
			if (has_significant_value(values, x, y, PacketBlockWidth, PacketBlockHeight))
				cost += 8;

	constexpr int BlockWidth = PacketBlockWidth / 4;
	constexpr int BlockHeight = PacketBlockHeight / 4;

	for (int y = 0; y < 64; y += BlockHeight)
	{
		for (int x = 0; x < 64; x += BlockWidth)
		{
			int mag = max_magnitude(values, x, y, BlockWidth, BlockHeight);

			constexpr int NumSubBlocksX = BlockWidth / SubBlockWidth;
			constexpr int NumSubBlocksY = BlockHeight / SubBlockHeight;

			if (mag != 0)
			{
				cost += 2 * NumSubBlocksX * NumSubBlocksY / 8; // 2 bits to encode planes.
				cost += 1; // 4 bits to encode Q_bits, 4 bits to encode quant scale per block.
			}
			else
			{
				continue;
			}

			constexpr int MaxDeltaQ = 3;

			uint32_t q_bits = 0;
			{
				uint32_t num_magnitude_bits = 32 - Util::leading_zeroes(mag);
				if (num_magnitude_bits > MaxDeltaQ)
					q_bits = num_magnitude_bits - MaxDeltaQ;
			}

			int weight_bits = 0;

			for (int subblock_y = 0; subblock_y < NumSubBlocksY; subblock_y++)
			{
				for (int subblock_x = 0; subblock_x < NumSubBlocksX; subblock_x++)
				{
					int subblock_mag = max_magnitude(values,
					                                 x + subblock_x * SubBlockWidth,
					                                 y + subblock_y * SubBlockHeight,
					                                 SubBlockWidth, SubBlockHeight);

					uint32_t num_magnitude_bits = subblock_mag != 0 ? (32 - Util::leading_zeroes(subblock_mag)) : 0;
					num_magnitude_bits = std::max(num_magnitude_bits, q_bits);
					weight_bits += SubBlockWidth * SubBlockHeight * num_magnitude_bits;
				}
			}

			int num_sign_bits = num_significant_values(values, x, y, BlockWidth, BlockHeight);
			//cost += 4 * ((weight_bits + num_sign_bits + 31) / 32);
			cost += ((weight_bits + num_sign_bits + 7) / 8);
		}
	}

	return cost;
}

void Encoder::Impl::analyze_alternative_packing(const void *mapped_meta, const void *mapped_bitstream) const
{
	auto *meta = static_cast<const BitstreamPacket *>(mapped_meta);
	auto *bitstream = static_cast<const uint32_t *>(mapped_bitstream);

	int cost_32x32_quad = 0;
	int cost_32x32_horiz = 0;
	int cost_32x32_vert = 0;
	int cost_64x32 = 0;
	int cost_64x64 = 0;

	for (int component = 0; component < NumComponents; component++)
	{
		for (int level = 0; level < DecompositionLevels; level++)
		{
			// Ignore top-level CbCr when doing 420 subsampling.
			if (level == 0 && component != 0)
				continue;

			auto band_width = wavelet_img->get_width(level);
			auto band_height = wavelet_img->get_height(level);
			int blocks_x_64x64 = (band_width + 63) / 64;
			int blocks_y_64x64 = (band_height + 63) / 64;

			for (int band = 3; band >= (level == DecompositionLevels - 1 ? 0 : 1); band--)
			{
				auto &block_mapping = block_meta[component][level][band];

				for (int block_y = 0; block_y < blocks_y_64x64; block_y++)
				{
					for (int block_x = 0; block_x < blocks_x_64x64; block_x++)
					{
						int block_index = block_mapping.block_offset_64x64 + block_y * block_mapping.block_stride_64x64 + block_x;
						if (meta[block_index].num_words == 0)
							continue;

						int dequant_values[64][64] = {};

						const auto &mapping = block_64x64_to_16x16_mapping[block_index];

						auto *header = reinterpret_cast<const BitstreamHeader *>(bitstream + meta[block_index].offset_u32);
						int blocks_16x16 = int(Util::popcount32(header->ballot));

						auto *control_words = bitstream + meta[block_index].offset_u32 + 2;
						auto *payload_words = control_words + blocks_16x16;

						Util::for_each_bit(header->ballot, [&](unsigned bit) {
							int block_16x16_x = int(bit & 3);
							int block_16x16_y = int(bit >> 2);
							int block_16x16 = mapping.block_offset_16x16 + mapping.block_stride_16x16 * block_16x16_y + block_16x16_x;
							auto &mapping_16x16 = block_meta_16x16[block_16x16];
							auto q_bits = (*control_words >> 16) & 0xf;

							Util::for_each_bit(mapping_16x16.block_mask, [&](unsigned bit_offset) {
								auto num_planes = q_bits + ((*control_words >> bit_offset) & 0x3);
								if (num_planes == 0)
									return;
								num_planes++;

								int subblock_x = int(bit_offset >> 3u) & 1;
								int subblock_y = int(bit_offset >> 1u) & 3;

								int base_x = block_16x16_x * 16 + subblock_x * 8;
								int base_y = block_16x16_y * 16 + subblock_y * 4;

								for (int y = 0; y < 4; y++)
								{
									for (int x = 0; x < 8; x++)
									{
										int swizzled = 0;
										swizzled |= ((x >> 0) & 1) << 0;
										swizzled |= ((y >> 0) & 3) << 1;
										swizzled |= ((x >> 1) & 3) << 3;
										assert(swizzled < 32);

										for (uint32_t plane = 1; plane < num_planes; plane++)
										{
											dequant_values[base_y + y][base_x + x] <<= 1;
											dequant_values[base_y + y][base_x + x] |= int(payload_words[plane] >> swizzled) & 1;
										}

										if ((payload_words[0] & (1u << swizzled)) != 0)
											dequant_values[base_y + y][base_x + x] *= -1;
									}
								}

								payload_words += num_planes;
							});

							control_words++;
						});

						cost_32x32_quad += analyze_cost<32, 32, 2, 2>(dequant_values);
						cost_32x32_horiz += analyze_cost<32, 32, 4, 2>(dequant_values);
						cost_32x32_vert += analyze_cost<32, 32, 2, 4>(dequant_values);
						cost_64x32 += analyze_cost<64, 32, 4, 4>(dequant_values);
						cost_64x64 += analyze_cost<64, 64, 8, 4>(dequant_values);

						auto payload_offset = payload_words - (bitstream + meta[block_index].offset_u32 + meta[block_index].num_words);
						if (payload_offset != 0)
							abort();
					}
				}
			}
		}
	}

	LOGI("32x32 (2x2) cost: %d bytes\n", cost_32x32_quad);
	LOGI("32x32 (4x2) cost: %d bytes\n", cost_32x32_horiz);
	LOGI("32x32 (2x4) cost: %d bytes\n", cost_32x32_vert);
	LOGI("64x32 cost: %d bytes\n", cost_64x32);
	LOGI("64x64 cost: %d bytes\n", cost_64x64);
}

void Encoder::Impl::report_stats(const void *mapped_meta, const void *mapped_bitstream) const
{
	auto *meta = static_cast<const BitstreamPacket *>(mapped_meta);
	auto *bitstream = static_cast<const uint32_t *>(mapped_bitstream);

	int total_pixels = 0;
	int total_words = 0;

	static const char *components[] = { "Y", "Cb", "Cr" };
	static const char *bands[] = { "LL", "HL", "LH", "HH" };

	constexpr int MaxPlanes = 16;
	int plane_histogram[MaxPlanes][256] = {};
	int total_planes[MaxPlanes] = {};

	for (int component = 0; component < NumComponents; component++)
	{
		for (int level = 0; level < DecompositionLevels; level++)
		{
			int total_words_in_level = 0;

			// Ignore top-level CbCr when doing 420 subsampling.
			if (level == 0 && component != 0)
				continue;

			auto band_width = wavelet_img->get_width(level);
			auto band_height = wavelet_img->get_height(level);
			int blocks_x_64x64 = (band_width + 63) / 64;
			int blocks_y_64x64 = (band_height + 63) / 64;

			for (int band = 3; band >= (level == DecompositionLevels - 1 ? 0 : 1); band--)
			{
				auto &block_mapping = block_meta[component][level][band];

				int words = 0;
				for (int block_y = 0; block_y < blocks_y_64x64; block_y++)
				{
					for (int block_x = 0; block_x < blocks_x_64x64; block_x++)
					{
						int block_index = block_mapping.block_offset_64x64 + block_y * block_mapping.block_stride_64x64 + block_x;
						if (meta[block_index].num_words == 0)
							continue;

						const auto &mapping = block_64x64_to_16x16_mapping[block_index];

						words += meta[block_index].num_words;

						auto *header = reinterpret_cast<const BitstreamHeader *>(bitstream + meta[block_index].offset_u32);
						int blocks_16x16 = int(Util::popcount32(header->ballot));

						auto *control_words = bitstream + meta[block_index].offset_u32 + 2;
						auto *payload_words = control_words + blocks_16x16;

						Util::for_each_bit(header->ballot, [&](unsigned bit) {
							int x = int(bit & 3);
							int y = int(bit >> 2);
							int block_16x16 = mapping.block_offset_16x16 + mapping.block_stride_16x16 * y + x;
							auto &mapping_16x16 = block_meta_16x16[block_16x16];
							auto q_bits = (*control_words >> 16) & 0xf;

							Util::for_each_bit(mapping_16x16.block_mask, [&](unsigned bit_offset) {
								auto num_planes = q_bits + ((*control_words >> bit_offset) & 0x3);
								if (num_planes != 0)
									num_planes++;

								for (uint32_t j = 0; j < num_planes; j++)
								{
									plane_histogram[j][(payload_words[j] >> 0) & 0xff]++;
									plane_histogram[j][(payload_words[j] >> 8) & 0xff]++;
									plane_histogram[j][(payload_words[j] >> 16) & 0xff]++;
									plane_histogram[j][(payload_words[j] >> 24) & 0xff]++;
									total_planes[j] += 4;
								}
								payload_words += num_planes;
							});

							control_words++;
						});

						auto payload_offset = payload_words - (bitstream + meta[block_index].offset_u32 + meta[block_index].num_words);
						if (payload_offset != 0)
							abort();
					}
				}

				int bytes = words * 4;
				double bpp = (bytes * 8.0) / (band_width * band_height);

				LOGI("%s: decomposition level %d, band %s: %.3f bpp\n",
				     components[component], level, bands[band], bpp);

				total_words += words;

				if (component == 0)
					total_pixels += band_width * band_height;

				total_words_in_level += words;
			}

			LOGI("%s: decomposition level %d: %d bytes\n", components[component], level, total_words_in_level * 4);
		}
	}

	double plane_entropy[MaxPlanes] = {};

	for (int i = 0; i < 256; i++)
	{
		for (int j = 0; j < MaxPlanes; j++)
		{
			if (total_planes[j] && plane_histogram[j][i])
			{
				auto p = double(plane_histogram[j][i]) / double(total_planes[j]);
				plane_entropy[j] -= p * log2(p);
			}
		}
	}

	for (int i = 0; i < MaxPlanes; i++)
	{
		LOGI("    Plane %d entropy: %.3f %%\n", i, 100.0 * plane_entropy[i] / 8.0);
		LOGI("    Plane %d bytes: %d\n", i, total_planes[i]);
	}

	LOGI("Overall: %.3f bpp\n", (total_words * 32.0) / total_pixels);

	analyze_alternative_packing(mapped_meta, mapped_bitstream);
}
#endif

void Encoder::Impl::compute_block_active_words(int bands, uint32_t *words, size_t word_count, const void *mapped_meta) const
{
	auto *meta = static_cast<const BitstreamPacket *>(mapped_meta);
	memset(words, 0, sizeof(uint32_t) * word_count);

	size_t num_active_blocks = get_num_active_blocks(bands);
	assert(word_count * 32 >= num_active_blocks);

	for (size_t i = 0; i < num_active_blocks; i++)
		if (meta[i].num_words)
			words[i / 32] |= 1u << (i % 32);
}

size_t Encoder::Impl::get_num_active_blocks(int bands) const
{
	assert(bands < DecompositionLevels);
	if (bands <= 0)
		return 0;

	int last_subband = bands == 1 ? 0 : 3;
	int last_band = bands - 1;

	auto &meta = block_meta[NumComponents - 1][DecompositionLevels - std::max<int>(1, last_band)][last_subband];
	return meta.block_offset_32x32 + meta.block_count_32x32;
}

bool Encoder::Impl::validate_bitstream(
		const uint32_t *bitstream_u32, const BitstreamPacket *meta, uint32_t block_index) const
{
	if (meta[block_index].num_words == 0)
		return true;

	bitstream_u32 += meta[block_index].offset_u32;
	auto *header = reinterpret_cast<const BitstreamHeader *>(bitstream_u32);
	if (header->block_index != block_index)
	{
		LOGI("Mismatch in block index. header: %u, meta: %u\n", header->block_index, block_index);
		return false;
	}

	if (header->payload_words != meta[block_index].num_words)
	{
		LOGI("Mismatch in payload words, header: %u, meta: %u\n", header->payload_words, meta[block_index].num_words);
		return false;
	}

	// 32x32 block layout:
	// N = popcount(ballot)
	// N * u16 control words. 2 bits per active 4x2 block.
	// N * u8 control words. 4 bits Q, 4 bits quant scale.
	// Plane data: M * u8.
	// Tightly packed sign data follows. Depends on number of significant values while decoding plane data.

	int blocks_8x8 = int(Util::popcount32(header->ballot));
	auto *bitstream_u8 = reinterpret_cast<const uint8_t *>(bitstream_u32);
	auto *block_control_words = reinterpret_cast<const uint16_t *>(bitstream_u32 + 2);
	auto *q_control_words = reinterpret_cast<const uint8_t *>(block_control_words + blocks_8x8);
	uint32_t offset = sizeof(BitstreamHeader) + 3 * blocks_8x8;

	if (offset > header->payload_words * 4)
	{
		LOGE("payload_words is not large enough.\n");
		return false;
	}

	const auto &mapping = block_32x32_to_8x8_mapping[header->block_index];
	bool invalid_packet = false;
	int num_significant_values = 0;

	Util::for_each_bit(header->ballot, [&](unsigned bit) {
		int x = int(bit & 3);
		int y = int(bit >> 2);

		if (x < mapping.block_width_8x8 && y < mapping.block_height_8x8)
		{
			auto q_bits = *q_control_words & 0xf;

			for (int subblock_offset = 0; subblock_offset < 16; subblock_offset += 2)
			{
				int num_planes = q_bits + ((*block_control_words >> subblock_offset) & 3);
				int plane_significance = 0;
				for (int plane = 0; plane < num_planes; plane++)
					plane_significance |= bitstream_u8[offset++];
				num_significant_values += int(Util::popcount32(plane_significance));
			}

			block_control_words++;
			q_control_words++;
		}
		else
		{
			LOGE("block_index %u: 8x8 block is out of bounds. (%d, %d) >= (%d, %d)\n",
			     block_index, x, y, mapping.block_width_8x8, mapping.block_height_8x8);
			invalid_packet = true;
		}
	});

	if (invalid_packet)
		return false;

	// We expect this many sign bits to have come through.
	offset += (num_significant_values + 7) / 8;

	auto offset_words = (offset + 3) / 4;

	if (offset_words != header->payload_words)
	{
		LOGE("Block index %u, offset %u != %u\n", block_index, offset_words, header->payload_words);
		return false;
	}

	return true;
}

size_t Encoder::Impl::packetize(Packet *packets, size_t packet_boundary, size_t padding_size,
                                void *output_bitstream_, size_t size,
                                const void *mapped_meta,
                                const void *mapped_bitstream) const
{
	size_t num_packets = 0;
	size_t size_in_packet = 0;
	size_t packet_offset = 0;
	size_t output_offset = 0;
	auto *meta = static_cast<const BitstreamPacket *>(mapped_meta);
	auto *input_bitstream = static_cast<const uint32_t *>(mapped_bitstream);
	auto *output_bitstream = static_cast<uint8_t *>(output_bitstream_);
	(void)size;

	size_t num_non_zero_blocks = 0;
	for (int i = 0; i < block_count_32x32; i++)
		if (meta[i].num_words != 0)
			num_non_zero_blocks++;

	BitstreamSequenceHeader header = {};
	header.width_minus_1 = width - 1;
	header.height_minus_1 = height - 1;
	header.sequence = reinterpret_cast<const BitstreamHeader *>(input_bitstream + meta[0].offset_u32)->sequence;
	header.extended = 1;
	header.code = BITSTREAM_EXTENDED_CODE_START_OF_FRAME;
	header.total_blocks = num_non_zero_blocks;
	header.chroma_resolution = chroma == ChromaSubsampling::Chroma444 ? CHROMA_RESOLUTION_444 : CHROMA_RESOLUTION_420;

	assert(sizeof(header) <= size);
	memcpy(output_bitstream, &header, sizeof(header));
	output_offset += sizeof(header);
	size_in_packet += sizeof(header);

	//for (int i = 0; i < block_count_32x32; i++)
	//	if (!validate_bitstream(input_bitstream, meta, i))
	//		return false;

	for (int i = 0; i < block_count_32x32; i++)
	{
		size_t packet_size = meta[i].num_words * sizeof(uint32_t);
		if (!packet_size)
			continue;

		if (size_in_packet + packet_size + padding_size > packet_boundary)
		{
			packets[num_packets++] = { packet_offset, size_in_packet };
			size_in_packet = 0;
			packet_offset = output_offset;
			padding_size = 0;
		}

		assert(output_offset + packet_size <= size);
		assert(packet_size >= sizeof(BitstreamHeader) / sizeof(uint32_t));

		uint16_t block = reinterpret_cast<const BitstreamHeader *>(input_bitstream + meta[i].offset_u32)->block_index;
		(void)block;
		assert(block == i);

		memcpy(output_bitstream + output_offset, input_bitstream + meta[i].offset_u32, packet_size);

		output_offset += packet_size;
		size_in_packet += packet_size;
	}

	if (size_in_packet)
		packets[num_packets++] = { packet_offset, size_in_packet };

	return num_packets;
}

bool Encoder::Impl::encode_quant_and_coding(
		Vulkan::CommandBuffer &cmd, const BitstreamBuffers &buffers, float quant_scale)
{
	cmd.enable_subgroup_size_control(true);

	if (!quant(cmd, quant_scale))
		return false;

	if (!analyze_rdo(cmd))
		return false;

	if (!resolve_rdo(cmd, buffers.target_size))
		return false;

	if (!block_packing(cmd, buffers, quant_scale))
		return false;

	cmd.enable_subgroup_size_control(false);
	return true;
}

void Encoder::Impl::clear_encode_buffers(CommandBuffer &cmd)
{
	rdo_epoch = (rdo_epoch + 1u) & 0x00ffffffu;
	if (rdo_epoch == 0u)
	{
		rdo_epoch = 1u;
		bucket_buffer_cleared = false;
	}

	cmd.fill_buffer(*payload_data, 0, 0, 2 * sizeof(uint32_t));
	if (!bucket_buffer_cleared)
	{
		cmd.fill_buffer(*bucket_buffer, 0);
		bucket_buffer_cleared = true;
	}
	else
	{
		cmd.fill_buffer(*bucket_buffer, 0, 0,
		                RDOBucketOffset + NumRDOBuckets * BlockSpaceSubdivision * sizeof(uint32_t));
	}
	cmd.fill_buffer(*quant_buffer, 0);
}

bool Encoder::Impl::encode_pre_transformed(
		Vulkan::CommandBuffer &cmd, const BitstreamBuffers &buffers, float quant_scale)
{
	clear_encode_buffers(cmd);

	// Don't need to read the payload offset counter until quantizer.
	cmd.barrier(VK_PIPELINE_STAGE_2_CLEAR_BIT, VK_ACCESS_TRANSFER_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
	            VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);

	return encode_quant_and_coding(cmd, buffers, quant_scale);
}

bool Encoder::Impl::encode(CommandBuffer &cmd, const ViewBuffers &views, const BitstreamBuffers &buffers)
{
	sequence_count = (sequence_count + 1) & SequenceCountMask;

	cmd.image_barrier(*wavelet_img_high_res, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL,
	                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0,
	                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);

	if (wavelet_img_low_res)
	{
		cmd.image_barrier(*wavelet_img_low_res, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);
	}

	clear_encode_buffers(cmd);

	// Fused DWT+Quant atomically allocates from payload_data.counter.
	cmd.barrier(VK_PIPELINE_STAGE_2_CLEAR_BIT, VK_ACCESS_TRANSFER_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
	            VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);

	cmd.enable_subgroup_size_control(true);
	if (!dwt_quant(cmd, views, -1.0f))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	if (!analyze_rdo(cmd))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	if (!resolve_rdo(cmd, buffers.target_size))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	if (!block_packing(cmd, buffers, -1.0f))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	cmd.enable_subgroup_size_control(false);
	return true;
}

bool Encoder::Impl::encode_rgb(CommandBuffer &cmd, const RGBInput &rgb, const BitstreamBuffers &buffers)
{
	sequence_count = (sequence_count + 1) & SequenceCountMask;

	cmd.image_barrier(*wavelet_img_high_res, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL,
	                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0,
	                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);

	if (wavelet_img_low_res)
	{
		cmd.image_barrier(*wavelet_img_low_res, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);
	}

	for (int i = 0; i < 2; i++)
	{
		cmd.image_barrier(*rgb.chroma_images[i], VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0,
		                  VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);
	}

	clear_encode_buffers(cmd);

	cmd.barrier(VK_PIPELINE_STAGE_2_CLEAR_BIT, VK_ACCESS_TRANSFER_WRITE_BIT,
	            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
	            VK_ACCESS_2_SHADER_STORAGE_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);

	cmd.enable_subgroup_size_control(true);
	if (!dwt_quant_rgb(cmd, rgb, -1.0f))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	if (!analyze_rdo(cmd))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	if (!resolve_rdo(cmd, buffers.target_size))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	if (!block_packing(cmd, buffers, -1.0f))
	{
		cmd.enable_subgroup_size_control(false);
		return false;
	}

	cmd.enable_subgroup_size_control(false);
	return true;
}

Encoder::Encoder()
{
	impl.reset(new Impl);
}

bool Encoder::init(Device *device, int width_, int height_, ChromaSubsampling chroma_, bool ll_only)
{
	auto ops = device->get_device_features().vk11_props.subgroupSupportedOperations;
	constexpr VkSubgroupFeatureFlags required_features =
			VK_SUBGROUP_FEATURE_ARITHMETIC_BIT |
			VK_SUBGROUP_FEATURE_SHUFFLE_BIT |
			VK_SUBGROUP_FEATURE_SHUFFLE_RELATIVE_BIT |
			VK_SUBGROUP_FEATURE_VOTE_BIT |
			VK_SUBGROUP_FEATURE_BALLOT_BIT |
			VK_SUBGROUP_FEATURE_CLUSTERED_BIT |
			VK_SUBGROUP_FEATURE_BASIC_BIT;

	if ((ops & required_features) != required_features)
	{
		LOGE("There are missing subgroup features. Device supports #%x, but requires #%x.\n",
		     ops, required_features);
		return false;
	}

	if (!device->get_device_features().vk12_features.storageBuffer8BitAccess)
		return false;
	if (!device->get_device_features().enabled_features.shaderInt16)
		return false;

	// This should cover any HW I care about.
	if (!device->supports_subgroup_size_log2(true, 4, 4) &&
	    !device->supports_subgroup_size_log2(true, 5, 5) &&
	    !device->supports_subgroup_size_log2(true, 6, 6))
		return false;

	return impl->init(device, width_, height_, chroma_, false, false, ll_only);
}

bool Encoder::encode(CommandBuffer &cmd, const ViewBuffers &views, const BitstreamBuffers &buffers)
{
	return impl->encode(cmd, views, buffers);
}

bool Encoder::encode_rgb(CommandBuffer &cmd, const RGBInput &rgb, const BitstreamBuffers &buffers)
{
	return impl->encode_rgb(cmd, rgb, buffers);
}

const Vulkan::ImageView &Encoder::get_wavelet_band(int component, int level)
{
	return *impl->component_layer_views[component][level];
}

bool Encoder::encode_pre_transformed(Vulkan::CommandBuffer &cmd, const BitstreamBuffers &buffers, float quant_scale)
{
	return impl->encode_pre_transformed(cmd, buffers, quant_scale);
}

size_t Encoder::compute_num_packets(const void *meta, size_t packet_boundary, size_t padding_size) const
{
	return impl->compute_num_packets(meta, packet_boundary, padding_size);
}

size_t Encoder::compute_num_critical_packets(int bands, const void *meta, size_t packet_boundary, size_t padding_size) const
{
	return impl->compute_num_critical_packets(bands, meta, packet_boundary, padding_size);
}

size_t Encoder::packetize(Packet *packets, size_t packet_boundary,
                          void *bitstream, size_t size,
                          const void *mapped_meta, const void *mapped_bitstream,
                          size_t padding_size) const
{
	return impl->packetize(packets, packet_boundary, padding_size, bitstream, size, mapped_meta, mapped_bitstream);
}

void Encoder::report_stats(const void *, const void *) const
{
	//impl->report_stats(mapped_meta, mapped_bitstream);
}

uint64_t Encoder::get_meta_required_size() const
{
	return impl->block_count_32x32 * sizeof(BitstreamPacket);
}

size_t Encoder::get_num_active_blocks(int bands) const
{
	return impl->get_num_active_blocks(bands);
}

void Encoder::compute_block_active_words(int bands, uint32_t *words, size_t word_count, const void *mapped_meta) const
{
	impl->compute_block_active_words(bands, words, word_count, mapped_meta);
}

Encoder::~Encoder()
{
}
}
