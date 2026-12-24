on writeImg(imgData, outPath, mime)
  set f to open for access POSIX file outPath with write permission
  try
    set eof f to 0
    write imgData to f
    close access f
    return mime
  on error
    try
      close access f
    end try
    return ""
  end try
end writeImg

on run argv
  set outPath to item 1 of argv
  try
    set res to my writeImg(the clipboard as «class PNGf», outPath, "image/png")
    if res is not "" then return res
  end try
  try
    set res to my writeImg(the clipboard as JPEG picture, outPath, "image/jpeg")
    if res is not "" then return res
  end try
  return ""
end run
