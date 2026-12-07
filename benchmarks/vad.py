from pathlib import Path
import sys
import numpy as np
import onnxruntime as ort
import subprocess

model_path = Path(sys.argv[2])
shared = Path(sys.argv[1])
rate = 16000
width = 512
opts = ort.SessionOptions()
opts.intra_op_num_threads = opts.inter_op_num_threads = 1
model = ort.InferenceSession(str(model_path), sess_options=opts,
                             providers=["CPUExecutionProvider"])

def decode(path):
    return np.frombuffer(subprocess.check_output(
        ['ffmpeg','-v','error','-i',path,'-map','0:a:0','-ac','1','-ar',str(rate),'-f','f32le','-']),
        dtype='<f4')

def score(frames):
    state = np.zeros((2, 1, 128), dtype=np.float32)
    context = np.zeros((1, 64), dtype=np.float32)
    result = []
    for frame in frames:
        features = np.concatenate([context, frame[None, :]], axis=1)
        prob, state = model.run(None, {"input": features, "state": state, "sr": np.array(rate, dtype=np.int64)})
        result.append(float(prob.item()))
        context = features[:, -64:]
    return np.array(result)

speech = [decode(shared / 'references' / f'ref-{i}.wav') for i in [1,2,3]]
rng = np.random.default_rng(56006)
def place(pieces, noise=0):
    x = rng.normal(0, noise, (rate * 46, 2)).astype(np.float32)
    mask = np.zeros(len(x), dtype=bool)
    for start, clip, left, right in pieces:
        n = int(start * rate)
        x[n:n+len(clip)] += clip[:,None] * np.array([left,right])
        mask[n:n+len(clip)] |= clip != 0
    return x, mask

cases = {
    "clean_shared_fixture": place([(8,speech[0],1,1),(21,speech[1],1,1),(33,speech[2],1,1)]),
    "quiet_single_channel": place([(17,speech[0],0,0.00003)]),
    "anti_phase": place([(17,speech[0],1,-1)]),
    "overlap_with_noise": place([(16,speech[0],1,0.02),(17,speech[1],0.02,1)], .0005),
    "short_acknowledgement": place([(20,speech[2][rate:rate+rate//4],1,0)]),
}
print('fixture, policy, missed labeled nonzero speech seconds, removed total seconds')
for name, (x, truth) in cases.items():
    frames = np.pad(x, ((0, (-len(x))%width),(0,0))).reshape(-1,width,2)
    mono = score(frames.mean(axis=2))
    channel = np.maximum(score(frames[:,:,0]),score(frames[:,:,1]))
    peak = np.abs(frames).max(axis=(1,2))
    keep = {
        "silero_mono_0.50": mono >= .5,
        "silero_any_channel_0.10": channel >= .1,
        "silero_any_channel_0.10+peak_-80dBFS": (channel >= .1) | (peak > .0001),
        "legacy_near_digital_-120dBFS": peak > .000001,
        "exact_zero_all_channels": peak > 0,
    }
    guarded = "silero_any_channel_0.05+peak_-75dBFS"
    keep[guarded] = (channel >= .05) | (peak > 10 ** (-75 / 20))
    for label, active in keep.items():
        minimum, pad = (9, 1.75) if label == guarded else (8, 1.5)
        cuts = np.zeros(len(x), dtype=bool)
        indices = np.flatnonzero(np.diff(np.r_[True,active,True]))
        for a,b in indices.reshape(-1,2):
            if (b-a)*width >= minimum*rate:
                cuts[a*width+int(pad*rate):b*width-int(pad*rate)] = True
        print(f'{name}, {label}, {np.count_nonzero(cuts & truth)/rate:.6f}, {np.count_nonzero(cuts)/rate:.6f}')
