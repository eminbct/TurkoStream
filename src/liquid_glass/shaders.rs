//! GLSL shaders adapted from `bilalgursen/liquid-glass`
//! (commit `240f035e2157ef829b8855ea11abe10dda4d57c6`, MIT License):
//! `CONTROL_*`: `src/components/liquid-glass/controls/glass/runtime.ts`
//! (RangeSlider, Switch, Tabs lens — bevel normal, chromatic dispersion,
//! top reflection, frosted resting state, 3-band inner shading, cursor-leaning
//! rim light + fresnel, warm caustic, pointer light, dual drop shadow).
//!
//! Only the `#version` header is selected at runtime (`#version 300 es` on GLES
//! vs `#version 330 core` on Desktop OpenGL 3.3+) for native driver compatibility.

pub fn with_version(is_es: bool, body: &str) -> String {
    let header = if is_es {
        "#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\n"
    } else {
        "#version 330 core\n"
    };
    let mut out = String::with_capacity(header.len() + body.len());
    out.push_str(header);
    out.push_str(body);
    out
}

/// Vertex shader for `controls/glass/runtime.ts` lens quad.
pub const CONTROL_VERTEX_BODY: &str = r#"
layout(location = 0) in vec2 aPos;
layout(location = 1) in vec2 aUv;
out vec2 vUv;
void main() {
  vUv = aUv;
  gl_Position = vec4(aPos, 0.0, 1.0);
}
"#;

/// Fragment shader adapted from `controls/glass/runtime.ts` (lines 140–346).
pub const CONTROL_FRAGMENT_BODY: &str = r"
layout( std140 ) uniform Lens {
  vec2 uSize;
  float uUnit;
  vec2 uCenter;
  vec2 uStretch;
  vec2 uHalf;
  float uRadius;
  float uBevel;
  float uRefract;
  vec2 uShift;
  float uMag;
  float uDisp;
  float uBlurC;
  float uBlurE;
  float uBlurShift;
  vec3 uSurface;
  float uTopRefl;
  vec3 uFrostCenter;
  vec3 uFrostEdge;
  float uFrost;
  float uInner;
  vec2 uLightDir;
  float uLightMix;
  float uDevicePx;
  float uRim;
  float uCaustic;
  vec4 uLight;
  float uLensOn;
  float u_fill;
  vec4 u_fill_color;
  vec4 u_track_color;
  vec3 u_track;
  float uShSoft;
  float uShOff;
  float uShOp;
};
uniform sampler2D uBack;

in vec2 vUv;
out vec4 outColor;

vec2 px;
vec2 p;
vec4 base;
vec2 local;
vec2 q;
float dist;
vec2 qH;
float h;
vec2 qHx;
vec2 qHy;
vec3 normal;
float depth;
float edge;
vec2 qDx;
vec2 qDy;
vec2 sdfDir;
vec2 refr;
vec2 origin;
vec2 magnified;
vec2 atG;
vec2 uvG;
float disp;
vec2 atR;
vec2 uvR;
vec2 stR;
float lod;
vec4 texelR;
vec2 uvGreen;
vec2 stG;
vec4 texelG;
vec2 atB;
vec2 uvB;
vec2 stB;
vec4 texelB;
vec3 glass;
float up;
float left;
float right;
float down;
float lightCos;
float facing;
vec3 rimCol;
float away;
float rimW;
float aa;
float mask;
vec2 qNear;
vec2 qFar;
float keep;
// Premultiplied RGBA, including refracted samples. Slider coordinates are
// top-down device pixels. Widen the AA band for the bevel's blur footprint.
float pill(vec2 point, float width, float radius, float feather) {
  point.x -= clamp(point.x, radius, max(radius, width - radius));
  return 1.0 - smoothstep(-feather, feather, length(point) - radius);
}

vec4 backdrop(vec2 uv, float level) {
  if (u_track.y > 0.0) {
    vec2 point = vec2(uv.x, 0.5 - uv.y) * uSize - vec2(u_track.x, 0.0);
    float r = u_track.z * 0.5;
    float aaWidth = 0.75 * exp2(level);
    float track = pill(point, u_track.y, r, aaWidth) * u_track_color.a;
    float fill = u_fill > 0.0 ? pill(point, u_track.y * u_fill, r, aaWidth) * u_fill_color.a : 0.0;
    return vec4(u_fill_color.rgb, 1.0) * fill
         + vec4(u_track_color.rgb, 1.0) * track * (1.0 - fill);
  }
  vec4 cached = textureLod(uBack, uv, level);
  cached.rgb = mix(cached.rgb, u_fill_color.rgb * cached.a, u_fill * u_fill_color.a);
  return cached;
}

void main() {
  px = ( vec2( vUv.x, ( 1.0 - vUv.y ) ) * uSize );
  p = ( px / vec2( uUnit ) );
  base = backdrop(vUv, 0.0);

  // The lens: this pixel from its centre, and how far outside its edge (negative inside)
  local = ( ( p - uCenter ) / uStretch );
  q = ( ( abs( local ) - uHalf ) + vec2( uRadius ) );
  dist = ( ( length( max( q, 0.0 ) ) + min( max( q.x, q.y ), 0.0 ) ) - uRadius );

  // Compute derivatives before divergent control flow. Most of a long seek
  // strip is outside the lens and needs no normals or RGB refraction.
  aa = max(fwidth(dist), 0.0001);
  mask = (1.0 - smoothstep(-aa, aa, dist)) * uLensOn;
  // Dual drop shadow
  qNear = ( ( abs( ( local - vec2( 0.0, uShOff ) ) ) - uHalf ) + vec2( uRadius ) );
  qFar = ( ( abs( ( local - vec2( 0.0, ( uShOff * 1.6 ) ) ) ) - uHalf ) + vec2( uRadius ) );
  keep = pow( clamp( ( 1.0 - ( ( clamp( ( ( ( ( ( 1.0 - smoothstep( -6.0, uShSoft, ( ( length( max( qNear, 0.0 ) ) + min( max( qNear.x, qNear.y ), 0.0 ) ) - uRadius ) ) ) * uShOp ) + ( ( 1.0 - smoothstep( -10.0, ( uShSoft * 1.5 ), ( ( length( max( qFar, 0.0 ) ) + min( max( qFar.x, qFar.y ), 0.0 ) ) - uRadius ) ) ) * uShOp ) ) * ( ( smoothstep( -0.1, 0.9, ( local.y / uHalf.y ) ) * 0.92 ) + 0.08 ) ) * smoothstep( -4.0, 14.0, dist ) ), 0.0, 0.85 ) * smoothstep( 0.0, 14.0, min( min( px.x, px.y ), min( ( uSize.x - px.x ), ( uSize.y - px.y ) ) ) ) ) * uLensOn ) ), 0.0, 1.0 ), 0.45454545454545453 );

  vec4 shadedBase = vec4(base.rgb * keep, 1.0 - (1.0 - base.a) * keep);
  if (mask <= 0.0) {
    outColor = shadedBase;
    return;
  }

  // Surface normal from the bevel height field (0 at the rim, 1 across the flat middle)
  qH = ( ( abs( local ) - uHalf ) + vec2( uRadius ) );
  h = sqrt( ( 1.0 - pow( ( 1.0 - pow( clamp( ( ( - ( ( length( max( qH, 0.0 ) ) + min( max( qH.x, qH.y ), 0.0 ) ) - uRadius ) ) / uBevel ), 0.0, 1.0 ), 0.7142857142857143 ) ), 2.0 ) ) );
  qHx = ( ( abs( ( local + vec2( 1.25, 0.0 ) ) ) - uHalf ) + vec2( uRadius ) );
  qHy = ( ( abs( ( local + vec2( 0.0, 1.25 ) ) ) - uHalf ) + vec2( uRadius ) );
  normal = normalize( vec3( ( - ( ( vec2( ( sqrt( ( 1.0 - pow( ( 1.0 - pow( clamp( ( ( - ( ( length( max( qHx, 0.0 ) ) + min( max( qHx.x, qHx.y ), 0.0 ) ) - uRadius ) ) / uBevel ), 0.0, 1.0 ), 0.7142857142857143 ) ), 2.0 ) ) ) - h ), ( sqrt( ( 1.0 - pow( ( 1.0 - pow( clamp( ( ( - ( ( length( max( qHy, 0.0 ) ) + min( max( qHy.x, qHy.y ), 0.0 ) ) - uRadius ) ) / uBevel ), 0.0, 1.0 ), 0.7142857142857143 ) ), 2.0 ) ) ) - h ) ) / vec2( 1.25 ) ) * vec2( 42.0 ) ) ), 1.0 ) );
  depth = clamp( ( 1.0 - h ), 0.0, 1.0 );
  edge = 1.0 - smoothstep(0.0, uBevel * 0.35, -dist);
  qDx = ( ( abs( ( local + vec2( 1.25, 0.0 ) ) ) - uHalf ) + vec2( uRadius ) );
  qDy = ( ( abs( ( local + vec2( 0.0, 1.25 ) ) ) - uHalf ) + vec2( uRadius ) );
  sdfDir = normalize( vec2( ( ( ( length( max( qDx, 0.0 ) ) + min( max( qDx.x, qDx.y ), 0.0 ) ) - uRadius ) - dist ), ( ( ( length( max( qDy, 0.0 ) ) + min( max( qDy.x, qDy.y ), 0.0 ) ) - uRadius ) - dist ) ) + vec2( 1e-6 ) );

  // Refraction with chromatic dispersion
  refr = -sdfDir * (0.76 * uRefract * pow(edge, 1.6));
  origin = ( uCenter + uShift );
  magnified = ( local * vec2( ( 1.0 / ( ( uMag * h ) + 1.0 ) ) ) );
  atG = ( ( ( origin + magnified ) + refr ) * vec2( uUnit ) );
  uvG = clamp( vec2( ( atG.x / uSize.x ), ( 1.0 - ( atG.y / uSize.y ) ) ), vec2( 0.0005, 0.0005 ), vec2( 0.9995, 0.9995 ) );
  disp = min(uDisp * 0.22, 0.4 / max(1.0, length(refr) * uUnit));
  atR = ( ( ( origin + magnified ) + ( refr * vec2( ( disp + 1.0 ) ) ) ) * vec2( uUnit ) );
  uvR = clamp( vec2( ( atR.x / uSize.x ), ( 1.0 - ( atR.y / uSize.y ) ) ), vec2( 0.0005, 0.0005 ), vec2( 0.9995, 0.9995 ) );
  stR = uvR;
  lod = max( ( mix( uBlurC, uBlurE, pow( edge, 1.3 ) ) + uBlurShift ), 0.0 );
  texelR = backdrop(stR, lod);
  uvGreen = uvG;
  stG = uvGreen;
  texelG = backdrop(stG, lod);
  atB = ( ( ( origin + magnified ) + ( refr * vec2( ( 1.0 - disp ) ) ) ) * vec2( uUnit ) );
  uvB = clamp( vec2( ( atB.x / uSize.x ), ( 1.0 - ( atB.y / uSize.y ) ) ), vec2( 0.0005, 0.0005 ), vec2( 0.9995, 0.9995 ) );
  stB = uvB;
  texelB = backdrop(stB, lod);
  glass = vec3( ( texelR.xyz + ( vec3( ( 1.0 - texelR.w ) ) * uSurface ) ).x, ( texelG.xyz + ( vec3( ( 1.0 - texelG.w ) ) * uSurface ) ).y, ( texelB.xyz + ( vec3( ( 1.0 - texelB.w ) ) * uSurface ) ).z );

  const vec3 warm = vec3(242.0, 239.0, 234.0) / 255.0;
  const vec3 mint = vec3(143.0, 220.0, 180.0) / 255.0;
  float top = 1.0 - smoothstep(-0.05, 0.75, local.y / uHalf.y);
  glass = mix(glass, warm, top * uTopRefl * 0.24);

  // Frosted resting state
  glass = mix( glass, mix( uFrostCenter, uFrostEdge, pow( depth, 1.6 ) ), uFrost );

  // Inner shading
  up = clamp( ( - sdfDir.y ), 0.0, 1.0 );
  left = clamp( ( - sdfDir.x ), 0.0, 1.0 );
  right = clamp( sdfDir.x, 0.0, 1.0 );
  down = clamp( sdfDir.y, 0.0, 1.0 );
  glass = ( glass * vec3( pow( clamp( ( 1.0 - ( ( ( smoothstep( ( uBevel * -0.19 ), ( uBevel * -0.024 ), dist ) * ( ( ( up + ( left * 0.6 ) ) + ( right * 0.3 ) ) + ( down * 0.15 ) ) ) * uInner ) * 2.2 ) ), 0.0, 1.0 ), 0.45454545454545453 ) ) );
  glass = ( glass * vec3( pow( clamp( ( 1.0 - ( ( ( smoothstep( ( uBevel * -0.73 ), ( uBevel * -0.13 ), dist ) * left ) * uInner ) * 2.0 ) ), 0.0, 1.0 ), 0.45454545454545453 ) ) );
  glass = ( glass * vec3( pow( clamp( ( 1.0 - ( ( ( exp( ( - pow( ( ( dist + ( uBevel * 0.45 ) ) / ( uBevel * 0.26 ) ), 2.0 ) ) ) * ( ( ( ( right * 0.9 ) + ( up * 0.5 ) ) + ( left * 0.4 ) ) + ( down * 0.3 ) ) ) * uInner ) * 1.5 ) ), 0.0, 1.0 ), 0.45454545454545453 ) ) );

  // Leading edge of a 145° gradient in top-down coordinates.
  vec2 axis = vec2(-0.573576, -0.819152);
  lightCos = dot(sdfDir, mix(axis, uLightDir, uLightMix * 0.24));
  facing = max(lightCos, 0.0);
  away = max(-lightCos, 0.0);
  rimW = max(uDevicePx, 1.0);
  float band = 1.0 - smoothstep(0.0, rimW * 1.35, abs(dist + rimW));
  float fresnel = pow(clamp(1.0 - normal.z, 0.0, 1.0), 4.0);
  float spec = 0.10 + 0.48 * facing * facing + 0.20 * away * away;
  rimCol = mix(warm, mint, 0.10 * away);
  float lightTheme = smoothstep(0.4, 0.8, uSurface.g);
  glass *= 1.0 - lightTheme * away * band * 0.12;
  glass = mix(glass, rimCol, band * spec * uRim + fresnel * 0.055);
  glass += mix(warm, mint, 0.12) * smoothstep(0.72, 0.98, depth) * down * uCaustic * 0.55;

  // Pointer light (LIGHT)
  glass = mix( glass, warm, ( uLight.w * max( ( 1.0 - ( length( ( ( p - uCenter ) - uLight.xy ) ) / max( uLight.z, 0.001 ) ) ), 0.0 ) ) );

  outColor = mix(shadedBase, vec4(clamp(glass, 0.0, 1.0), 1.0), mask);
}
";
