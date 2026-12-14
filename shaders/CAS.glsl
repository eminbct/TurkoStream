// LICENSE
// =======
// Copyright (c) 2017-2019 Advanced Micro Devices, Inc. All rights reserved.
// -------
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation
// files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy,
// modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
// -------
// The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
// Software.
// -------
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
// WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE,
// ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

// FidelityFX Contrast Adaptive Sharpening 1.2 by AMD
// ported to mpv by agyild

// Changelog
// 2022
// - Optimized texture lookups for OpenGL 4.0+, DirectX 10+, and OpenGL ES 3.1+
// - Changed rcp + mul operations to div for better clarity when CAS_GO_SLOWER is set to 1, since the compiler should automatically
// optimize those instructions anyway.
// - Made it directly operate on LUMA plane, since the original shader was operating on LUMA by deriving it from RGB. This should
// cause a major increase in performance, especially on OpenGL 4.0+ renderers (4 texture lookups vs. 16)
// - Removed transparency preservation mechanism since the alpha channel is a separate source plan than LUMA
// - Removed final blending between the original and the sharpened pixels since it was redundant
// 
// 2026-11-17
// - Replaced the hardcoded TRC functions with libplacebo's builtin linearize/delinearize functions
// - Added tunable parameter support
// - SHARPENING is renamed as Sharpness to follow the same convention as the other shaders (i.e., NIS, FSR, SGSR)
// - CAS_GO_SLOWER parameter is renamed as UsePreciseMath as per FidelityFX SDK v1.1.4
// - Removed the !WHEN constraint which should always apply the sharpen effect, not just for non-scaled playback
// - Replaced per-pixel peak division with a precomputed reciprocal multiply (invPeak)
// - Replaced HOOKED_texOff calls with integer texelFetch lookups on HOOKED_raw and factored out shared HOOKED_gather offsets
// - Added //!COMPONENTS 1 to both passes and eliminated dead channel writes in the linearization pass
// - Changed UsePreciseMath default from 0 to 1 for better precision and SFU utilization on modern GPUs
//
// 2026-12-07 (TurkoStream)
// - Runs once at output resolution (POSTKERNEL, after mpv's scaler and any prescaler) on RGB, per channel as in AMD's
//   reference CAS: no sharpening before a downscale, no blur of the result by a later dscale, and RGB sources work.
// - Single pass: taps are linearized inline (libplacebo linearize() follows the hooked image's own transfer).
// - Edge taps use HOOKED_texOff (clamped) instead of out-of-range texelFetch; division guarded against black.

// User variables

//!PARAM Sharpness
//!DESC Adjusts the range the shader adapts to high contrast (0 is not all the way off).  Higher values = more high contrast sharpening.
//!TYPE CONSTANT float
//!MINIMUM 0.0
//!MAXIMUM 1.0
0.0

//!PARAM BetterDiagonals
//!DESC If set to 0, drops certain math and texture lookup operations for better performance. This is only useful on pre-OpenGL 4.0 renderers and there is no need to disable it otherwise.
//!TYPE DEFINE
//!MINIMUM 0
//!MAXIMUM 1
1

//!PARAM UsePreciseMath
//!DESC If set to 1, disables the use of optimized approximate transcendental functions which might slightly increase accuracy in exchange of performance.
//!TYPE DEFINE
//!MINIMUM 0
//!MAXIMUM 1
1

//!HOOK POSTKERNEL
//!BIND HOOKED
//!DESC FidelityFX Contrast Adaptive Sharpening (CAS) v1.2 (RGB, output resolution)

vec3 casTap(vec2 o) {
	return clamp(linearize(vec4(clamp(HOOKED_texOff(o).rgb, 0.0, 1.0), 1.0)).rgb, 0.0, 1.0);
}

vec4 hook()
{
	// 3x3 neighbourhood around 'e':
	//  a b c
	//  d(e)f
	//  g h i
	vec3 b = casTap(vec2( 0.0, -1.0));
	vec3 d = casTap(vec2(-1.0,  0.0));
	vec3 e = casTap(vec2( 0.0,  0.0));
	vec3 f = casTap(vec2( 1.0,  0.0));
	vec3 h = casTap(vec2( 0.0,  1.0));

	// Soft min and max (2x bigger with the diagonals, factored out).
	vec3 mnRGB = min(min(min(d, e), min(f, b)), h);
	vec3 mxRGB = max(max(max(d, e), max(f, b)), h);
#if (BetterDiagonals == 1)
	vec3 a = casTap(vec2(-1.0, -1.0));
	vec3 c = casTap(vec2( 1.0, -1.0));
	vec3 g = casTap(vec2(-1.0,  1.0));
	vec3 i = casTap(vec2( 1.0,  1.0));
	mnRGB += min(mnRGB, min(min(a, c), min(g, i)));
	mxRGB += max(mxRGB, max(max(a, c), max(g, i)));
	const float bdval = 2.0;
#else
	const float bdval = 1.0;
#endif

	// Smooth minimum distance to signal limit divided by smooth max.
	vec3 ampRGB = clamp(min(mnRGB, vec3(bdval) - mxRGB) / max(mxRGB, vec3(1e-5)), 0.0, 1.0);
	// Shaping amount of sharpening.
	ampRGB = sqrt(ampRGB);

	// Filter shape:  0 w 0 / w 1 w / 0 w 0
	const float invPeak = -1.0 / mix(8.0, 5.0, clamp(Sharpness, 0.0, 1.0));
	vec3 wRGB = ampRGB * invPeak;
	vec3 pix = clamp(((b + d + f + h) * wRGB + e) / (1.0 + 4.0 * wRGB), 0.0, 1.0);

	return vec4(delinearize(vec4(pix, 1.0)).rgb, HOOKED_texOff(vec2(0.0)).a);
}