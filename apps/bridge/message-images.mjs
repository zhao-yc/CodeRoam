import fs from 'node:fs';
import path from 'node:path';
import {BridgeError} from '../../packages/protocol/contracts.mjs';
import {MAX_IMAGE_BYTES, validateImages} from '../../packages/protocol/images.mjs';

/** 仅从桌面回复的 Markdown 图片语法提取本地附件；代码示例不作为文件读取。 */
export function assistantImages(text) {
  const parts = [];
  const pattern = /`{3,}[\s\S]*?(?:`{3,}|$)|~{3,}[\s\S]*?(?:~{3,}|$)|`+[^`\n]*`+|\\!|!\[([^\]\n]*)\]\([ \t]*(?:<([^>\n]+)>|((?:[^()\n]|\([^()\n]*\))+))[ \t]*\)/g;
  // 只用消息内序号替换目标，不能插入换行，否则 Markdown 表格会被从单元格处截断。
  text = text.replace(pattern, (match,alt,angle,plain) => {
    if (alt === undefined) return match;
    const file = (angle ?? plain).trim();
    if (!path.isAbsolute(file) || /^[\\/]{2}/.test(file)) return match;
    if (parts.length >= 3 || !/\.jpe?g$|\.png$/i.test(file)) return `[${alt} · 暂不支持预览]`;
    const index = parts.push({type:'localImage',path:file}) - 1;
    return `![${alt}](coderoam-image:${index})`;
  });
  return {text,parts};
}

/** CLI 回复只能访问本项目或当前实例内属于本聊天的可视化图片，路径始终来自电脑。 */
export function readAssistantImages(text, home, state, imageIndex) {
  const {parts} = assistantImages(text);
  const selected = imageIndex === undefined ? parts : parts.slice(imageIndex,imageIndex+1);
  const inside = (root,file) => {
    const relative = path.relative(root,file);
    return relative && relative !== '..' && !relative.startsWith('..'+path.sep) && !path.isAbsolute(relative);
  };
  for (const part of selected) {
    let allowed = false;
    try {
      const file = fs.realpathSync(part.path);
      const root = ['visualizations','generated_images'].map(dir=>path.join(home,dir)).find(dir=>inside(dir,part.path));
      if (root) {
        const dir = fs.realpathSync(root);
        allowed = inside(dir,file) && path.relative(dir,file).split(path.sep).includes(state.id);
      } else if (path.isAbsolute(state.cwd) && path.dirname(state.cwd) !== state.cwd && inside(state.cwd,part.path)) {
        allowed = inside(fs.realpathSync(state.cwd),file);
      }
    } catch { /* 不把系统异常中的路径带到手机。 */ }
    if (!allowed) throw new BridgeError('IMAGE_UNAVAILABLE','电脑上的原图不存在或无法预览');
  }
  return {imageCount:parts.length,images:readMessageImages(parts,imageIndex)};
}

/** 桌面和 CLI 共用同一分片边界，整图接口仍使用原有的小图预算。 */
export function imageResponse(message,{imageIndex,chunkIndex}) {
  if (!message?.images?.length) throw new BridgeError('IMAGE_UNAVAILABLE','当前聊天记录中未找到可预览的图片');
  if (imageIndex === undefined) return {images:message.images};
  const source=message.images[0], size=1024*1024, count=Math.ceil(source.length/size);
  if (!Number.isInteger(chunkIndex) || chunkIndex < 0 || chunkIndex >= count) throw new BridgeError('BAD_PARAMS','图片分片编号超出范围');
  return {imageCount:message.imageCount,chunkCount:count,data:source.slice(chunkIndex*size,(chunkIndex+1)*size)};
}

/** 仅读取桌面会话记录中的本地图片，不接受手机提供路径或网络地址。 */
function readAttachedImage(file, maxBytes = MAX_IMAGE_BYTES) {
  if(typeof file!=='string'||!path.isAbsolute(file)||/^\\\\|^\/\//.test(file)||file.includes('\0')||!['.png','.jpg','.jpeg'].includes(path.extname(file).toLowerCase()))throw new BridgeError('IMAGE_UNAVAILABLE','这张图片的保存格式暂不支持预览');
  let fd;
  try {
    // 拒绝链接、目录和特殊文件；打开后再次核对类型与大小，限定读取量。
    const entry=fs.lstatSync(file);
    if(!entry.isFile()||entry.isSymbolicLink())throw new BridgeError('IMAGE_UNAVAILABLE','这张图片的文件类型不支持预览');
    fd=fs.openSync(file,'r');
    const stat=fs.fstatSync(fd);
    if(!stat.isFile())throw new BridgeError('IMAGE_UNAVAILABLE','这张图片的文件类型不支持预览');
    if(stat.size>maxBytes)throw new BridgeError('IMAGE_TOO_LARGE','这张图片超过预览大小限制');
    const data=Buffer.alloc(stat.size);
    if(fs.readSync(fd,data,0,data.length,0)!==data.length)throw new BridgeError('IMAGE_UNAVAILABLE','图片文件发生变化，请重新加载');
    const mime=path.extname(file).toLowerCase()==='.png'?'png':'jpeg';
    return validateImages([`data:image/${mime};base64,${data.toString('base64')}`],maxBytes)[0];
  } catch(error) {
    if(error instanceof BridgeError)throw error;
    // 系统异常可能包含个人路径，统一转为不含路径的提示。
    throw new BridgeError('IMAGE_UNAVAILABLE',error.code==='ENOENT'?'电脑上的原图已不存在':'暂时无法读取电脑上的原图，请稍后重试');
  } finally { if(fd!==undefined)fs.closeSync(fd); }
}

/** 正常快照仅传图片数量；只有显式查看目标消息时才读取图片正文。 */
export function readMessageImages(parts, imageIndex) {
  // 分片预览允许较大的设计稿，但每次只读取目标图片，上传限制保持原值。
  const selected=imageIndex === undefined ? parts : parts.slice(imageIndex,imageIndex+1);
  const limit=imageIndex === undefined ? MAX_IMAGE_BYTES : 12 * 1024 * 1024;
  return selected.map(part=>part.type==='localImage'?readAttachedImage(part.path,limit):validateImages([part.url],limit)[0]);
}
