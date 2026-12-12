<?php

namespace yii\base;

class Component extends BaseObject
{
    public function __set($name, $value)
    {
    }

    public function behaviors()
    {
        return [];
    }
}
